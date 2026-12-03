pub mod command;
pub mod rollout;

pub use command::{
    AgentCommandReportRequest, CreateCommandRequest, RemoteCommand, RemoteCommandKind,
    RemoteCommandStatus,
};
pub use rollout::{
    CircuitBreakerConfig, CircuitBreakerState, CreateRolloutRequest, RolloutCampaign,
    RolloutDeviceState, RolloutStage, RolloutStageCounts, RolloutStatus, RolloutView,
    channel_allows_ring, device_bucket,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use doso_ota::{ArtifactType, BundleItem, Manifest, ManifestEnvelope, RollbackPolicy};
use ed25519_dalek::{
    Signer, SigningKey,
    pkcs8::{DecodePrivateKey, EncodePublicKey},
};
use hmac::{Hmac, Mac};
use rollout::{
    build_rollout_view, eligible_stage_for_device, evaluate_circuit_breaker, load_rollouts,
    maybe_auto_promote, persist_rollout, validate_rollout_id, validate_rollout_request,
};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    net::SocketAddr,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;
use url::form_urlencoded;
use uuid::Uuid;

type HmacSha1 = Hmac<Sha1>;
const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;
const MAX_JOB_MESSAGE_BYTES: usize = 4096;
const MAX_PHASE_HISTORY_EVENTS: usize = 64;
const MAX_PHASE_EVENT_MESSAGE_BYTES: usize = 512;
const MAX_RELEASE_REASON_BYTES: usize = 512;
/// Backdate signed manifest `issuedAtMs` slightly so robots whose clocks lag the cloud
/// server by small NTP drift do not reject freshly dispatched manifests as not-yet-valid.
const MANIFEST_CLOCK_SKEW_LEEWAY_MS: i64 = 60_000;
/// Offline-friendly TTL for public signed stable manifests cached on a phone before pushing
/// directly to a robot without internet connectivity (7 days).
const PUBLIC_OFFLINE_MANIFEST_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const MAX_PUBLIC_OFFLINE_MANIFEST_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

fn default_ring() -> String {
    "prod".into()
}

#[derive(Clone)]
pub struct Config {
    pub root: PathBuf,
    pub device_registry: PathBuf,
    pub verify_api_token: String,
    pub signing_key_path: PathBuf,
    pub signing_key_id: String,
    pub oss_bucket: String,
    pub oss_endpoint: String,
    pub oss_access_key_id: String,
    pub oss_access_key_secret: String,
    pub signed_url_ttl_seconds: u64,
    pub app_download_base_url: Option<String>,
    pub app_download_accel_prefix: Option<String>,
    pub rollout_auto_dispatch: bool,
}

fn parse_truthy_flag(raw: Option<&str>) -> bool {
    matches!(raw.map(str::trim), Some("1" | "true" | "TRUE" | "yes"))
}

pub fn parse_rollout_auto_dispatch(raw: Option<&str>) -> bool {
    parse_truthy_flag(raw)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceRecord {
    pub model: String,
    pub hardware_revision: String,
    pub enabled: bool,
    #[serde(default = "default_ring")]
    pub ring: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceEntry {
    pub device_id: String,
    pub model: String,
    pub hardware_revision: String,
    pub enabled: bool,
    pub ring: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpsertDeviceRequest {
    pub model: String,
    pub hardware_revision: String,
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
    #[serde(default = "default_ring")]
    pub ring: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceRegistryOverlay {
    #[serde(default)]
    upserts: BTreeMap<String, DeviceRecord>,
    #[serde(default)]
    deleted: BTreeSet<String>,
}

fn default_min_bootloader() -> String {
    "1.0.0".into()
}

fn default_min_brainstem() -> String {
    "0.0.1".into()
}

fn default_min_battery() -> u8 {
    20
}

fn default_health_timeout_ms() -> u64 {
    30_000
}

fn default_manifest_ttl_seconds() -> u64 {
    1800
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateBundleRequest {
    pub release_id: String,
    pub version: String,
    pub sequence: u64,
    pub channel: String,
    pub source_release_ids: Vec<String>,
    #[serde(default = "default_min_bootloader")]
    pub minimum_bootloader_version: String,
    #[serde(default = "default_min_brainstem")]
    pub minimum_brainstem_version: String,
    #[serde(default = "default_min_battery")]
    pub minimum_battery_percent: u8,
    #[serde(default, alias = "min_app_version")]
    pub min_app_version: Option<String>,
    #[serde(default)]
    pub requires: BTreeMap<String, String>,
    #[serde(default = "default_health_timeout_ms")]
    pub health_timeout_ms: u64,
    #[serde(default = "default_manifest_ttl_seconds")]
    pub manifest_ttl_seconds: u64,
    #[serde(default)]
    pub changelog: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseBundleItemSummary {
    pub component: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_type: Option<ArtifactType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_slot: Option<String>,
    pub artifact_size_bytes: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub requires: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseStatus {
    #[default]
    Active,
    Paused,
    Revoked,
}

impl ReleaseStatus {
    pub fn is_active(self) -> bool {
        self == Self::Active
    }

    pub fn error_code(self) -> &'static str {
        match self {
            Self::Active => "release_active",
            Self::Paused => "release_paused",
            Self::Revoked => "release_revoked",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseLifecycleRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseLifecycleResponse {
    pub release: ReleaseSummary,
    #[serde(default)]
    pub affected_rollout_ids: Vec<String>,
    #[serde(default)]
    pub cancelled_job_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReleaseTemplate {
    pub manifest: Manifest,
    #[serde(default)]
    pub object_key: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bundle_object_keys: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_object_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at_ms: Option<i64>,
    #[serde(default)]
    pub status: ReleaseStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_updated_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseSummary {
    pub release_id: String,
    pub version: String,
    pub sequence: u64,
    pub channel: String,
    pub model: String,
    pub hardware_revision: String,
    pub artifact_size_bytes: u64,
    pub artifact_sha256: String,
    #[serde(default)]
    pub artifact_type: ArtifactType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_app_version: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub requires: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundle_items: Vec<ReleaseBundleItemSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at_ms: Option<i64>,
    #[serde(default)]
    pub status: ReleaseStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_updated_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundle_object_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct JobPhaseEvent {
    pub phase: String,
    pub at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_downloaded: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartRequest {
    pub release_id: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentReportRequest {
    pub phase: String,
    #[serde(default, alias = "bytes_downloaded")]
    pub bytes_downloaded: Option<u64>,
    #[serde(default, alias = "current_version")]
    pub current_version: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub job_id: String,
    pub device_id: String,
    pub release_id: String,
    pub idempotency_key: String,
    pub phase: String,
    pub manifest: ManifestEnvelope,
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default)]
    pub bytes_downloaded: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phase_history: Vec<JobPhaseEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSummary {
    pub job_id: String,
    pub device_id: String,
    pub release_id: String,
    pub idempotency_key: String,
    pub phase: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub bytes_downloaded: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phase_history: Vec<JobPhaseEvent>,
}

impl From<&Job> for JobSummary {
    fn from(job: &Job) -> Self {
        Self {
            job_id: job.job_id.clone(),
            device_id: job.device_id.clone(),
            release_id: job.release_id.clone(),
            idempotency_key: job.idempotency_key.clone(),
            phase: job.phase.clone(),
            created_at_ms: job.created_at_ms,
            updated_at_ms: job.updated_at_ms,
            bytes_downloaded: job.bytes_downloaded,
            current_version: job.current_version.clone(),
            message: job.message.clone(),
            rollout_id: job.rollout_id.clone(),
            phase_history: job.phase_history.clone(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ListJobsQuery {
    device_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct AgentReadJobQuery {
    #[serde(default)]
    refresh: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentJobStatusResponse {
    pub job_id: String,
    pub device_id: String,
    pub phase: String,
    pub terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<ManifestEnvelope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AndroidAppReleaseTemplate {
    pub channel: String,
    pub version_name: String,
    pub version_code: u64,
    #[serde(default)]
    pub min_supported_code: u64,
    #[serde(default)]
    pub mandatory: bool,
    #[serde(default)]
    pub changelog: String,
    pub apk_sha256: String,
    pub apk_size_bytes: u64,
    pub object_key: String,
    #[serde(default)]
    pub published_at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AndroidAppPublishRequest {
    #[serde(default = "default_android_channel")]
    pub channel: String,
    pub version_name: String,
    pub version_code: u64,
    #[serde(default)]
    pub min_supported_code: u64,
    #[serde(default)]
    pub mandatory: bool,
    #[serde(default)]
    pub changelog: String,
    pub apk_sha256: String,
    pub apk_size_bytes: u64,
    pub object_key: String,
}

fn default_android_channel() -> String {
    "prod".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct AndroidAppLatestQuery {
    #[serde(default = "default_android_channel")]
    pub channel: String,
    #[serde(default)]
    pub version_code: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AndroidAppDownloadQuery {
    #[serde(default = "default_android_channel")]
    pub channel: String,
    #[serde(default)]
    pub version_code: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AndroidAppLatestResponse {
    pub channel: String,
    pub version_name: String,
    pub version_code: u64,
    pub min_supported_code: u64,
    pub mandatory: bool,
    pub update_available: bool,
    pub force_update: bool,
    pub changelog: String,
    pub apk_sha256: String,
    pub apk_size_bytes: u64,
    pub download_url: String,
    pub published_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AndroidAppReleaseSummary {
    pub channel: String,
    pub version_name: String,
    pub version_code: u64,
    pub object_key: String,
    pub sha256: String,
    pub published_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AndroidAppReleasesResponse {
    pub releases: Vec<AndroidAppReleaseSummary>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PublicFirmwareLatestQuery {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub hardware_revision: Option<String>,
    #[serde(default)]
    pub release_id: Option<String>,
    #[serde(default)]
    pub component: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PublicFirmwareDownloadQuery {
    pub release_id: String,
    #[serde(default)]
    pub component: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicFirmwareArtifact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_type: Option<ArtifactType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_slot: Option<String>,
    pub version: String,
    pub artifact_size_bytes: u64,
    pub artifact_sha256: String,
    pub download_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapAgentTemplate {
    pub version: String,
    pub arch: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub object_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicBootstrapAgent {
    pub version: String,
    pub arch: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub download_url: String,
    pub verify_key_pem: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicFirmwareLatestResponse {
    pub release: ReleaseSummary,
    pub manifest: ManifestEnvelope,
    pub manifest_expires_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    pub artifacts: Vec<PublicFirmwareArtifact>,
    pub available_releases: Vec<ReleaseSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_agent: Option<PublicBootstrapAgent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevicePolicyInfo {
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
pub struct DeviceRtLoopInfo {
    #[serde(default, alias = "max_tick_us")]
    pub max_tick_us: u64,
    #[serde(default, alias = "max_jitter_us")]
    pub max_jitter_us: u64,
    #[serde(default, alias = "max_mutex_wait_us")]
    pub max_mutex_wait_us: u64,
    #[serde(default)]
    pub ticks: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSafetySnapshot {
    #[serde(
        default,
        alias = "motor_output_enabled",
        skip_serializing_if = "Option::is_none"
    )]
    pub motor_output_enabled: Option<bool>,
    #[serde(default, alias = "cms_state", skip_serializing_if = "Option::is_none")]
    pub cms_state: Option<String>,
    #[serde(default, alias = "vbus_min_v", skip_serializing_if = "Option::is_none")]
    pub vbus_min_v: Option<f32>,
    #[serde(
        default,
        alias = "battery_percent",
        skip_serializing_if = "Option::is_none"
    )]
    pub battery_percent: Option<u8>,
    #[serde(
        default,
        alias = "online_mask",
        skip_serializing_if = "Option::is_none"
    )]
    pub online_mask: Option<u16>,
    #[serde(default, alias = "imu_fresh", skip_serializing_if = "Option::is_none")]
    pub imu_fresh: Option<bool>,
    #[serde(
        default,
        alias = "low_voltage_lockout",
        skip_serializing_if = "Option::is_none"
    )]
    pub low_voltage_lockout: Option<bool>,
    #[serde(
        default,
        alias = "battery_alert",
        skip_serializing_if = "Option::is_none"
    )]
    pub battery_alert: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceLocalJobSnapshot {
    #[serde(alias = "job_id")]
    pub job_id: String,
    #[serde(default)]
    pub origin: String,
    #[serde(alias = "release_id")]
    pub release_id: String,
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatusReportRequest {
    #[serde(default, alias = "boot_id")]
    pub boot_id: Option<String>,
    #[serde(default, alias = "firmware_version", alias = "version")]
    pub firmware_version: Option<String>,
    #[serde(default, alias = "release_id")]
    pub release_id: Option<String>,
    #[serde(default, alias = "brainstem_ready")]
    pub brainstem_ready: bool,
    #[serde(default, alias = "strategy_ready")]
    pub strategy_ready: bool,
    #[serde(default, alias = "can_read_only")]
    pub can_read_only: bool,
    #[serde(default, alias = "active_profile")]
    pub active_profile: Option<String>,
    #[serde(default)]
    pub slots: BTreeMap<String, String>,
    #[serde(default)]
    pub policies: Vec<DevicePolicyInfo>,
    #[serde(default, alias = "rt_loop", skip_serializing_if = "Option::is_none")]
    pub rt_loop: Option<DeviceRtLoopInfo>,
    #[serde(
        default,
        alias = "agent_version",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_version: Option<String>,
    #[serde(
        default,
        alias = "agent_git_sha",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_git_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety: Option<DeviceSafetySnapshot>,
    #[serde(default, alias = "local_job", skip_serializing_if = "Option::is_none")]
    pub local_job: Option<DeviceLocalJobSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatusRecord {
    pub device_id: String,
    pub reported_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_age_ms: Option<i64>,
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
    pub policies: Vec<DevicePolicyInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rt_loop: Option<DeviceRtLoopInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_git_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety: Option<DeviceSafetySnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_job: Option<DeviceLocalJobSnapshot>,
}

#[derive(Clone)]
struct AppState {
    config: Config,
    expected_token_hash: [u8; 32],
    signing_key: Arc<SigningKey>,
    devices_lock: Arc<Mutex<()>>,
    releases_lock: Arc<Mutex<()>>,
    jobs: Arc<Mutex<HashMap<String, Job>>>,
    rollouts: Arc<Mutex<HashMap<String, RolloutCampaign>>>,
    commands: Arc<Mutex<HashMap<String, RemoteCommand>>>,
}

pub fn build_router(config: Config) -> Result<Router> {
    ensure!(
        !config.verify_api_token.trim().is_empty(),
        "api_token_empty"
    );
    ensure!(
        !config.signing_key_id.trim().is_empty(),
        "signing_key_id_empty"
    );
    ensure!(!config.oss_bucket.trim().is_empty(), "oss_bucket_empty");
    ensure!(!config.oss_endpoint.trim().is_empty(), "oss_endpoint_empty");
    ensure!(
        config.signed_url_ttl_seconds >= 60,
        "signed_url_ttl_too_small"
    );
    // Validate registry and signing key up front so broken config fails fast at boot.
    let _ = load_effective_registry(&config.root, &config.device_registry)?;
    let signing_key = SigningKey::from_pkcs8_pem(&fs::read_to_string(&config.signing_key_path)?)?;
    let jobs = load_jobs(&config.root)?;
    let rollouts = load_rollouts(&config.root)?;
    let commands = command::load_commands(&config.root)?;
    let expected_token_hash =
        Sha256::digest(format!("Bearer {}", config.verify_api_token).as_bytes()).into();
    let state = AppState {
        config,
        expected_token_hash,
        signing_key: Arc::new(signing_key),
        devices_lock: Arc::new(Mutex::new(())),
        releases_lock: Arc::new(Mutex::new(())),
        jobs: Arc::new(Mutex::new(jobs)),
        rollouts: Arc::new(Mutex::new(rollouts)),
        commands: Arc::new(Mutex::new(commands)),
    };
    let protected = Router::new()
        .route(
            "/v1/releases",
            post(register_release).get(list_all_releases),
        )
        .route("/v1/releases/bundle", post(create_bundle_release))
        .route("/v1/releases/{release_id}/pause", post(pause_release))
        .route("/v1/releases/{release_id}/resume", post(resume_release))
        .route("/v1/releases/{release_id}/revoke", post(revoke_release))
        .route(
            "/v1/apps/android/releases",
            post(publish_android_app_release).get(list_android_app_releases),
        )
        .route("/v1/devices", get(list_devices))
        .route("/v1/devices/status", get(list_device_statuses))
        .route(
            "/v1/devices/{device_id}",
            put(upsert_device).delete(delete_device),
        )
        .route("/v1/devices/{device_id}/status", get(read_device_status))
        .route(
            "/v1/agent/devices/{device_id}/status",
            post(agent_report_device_status),
        )
        .route("/v1/jobs", get(list_jobs))
        .route("/v1/devices/{device_id}/firmware/releases", get(releases))
        .route(
            "/v1/devices/{device_id}/firmware/jobs",
            post(start_job).get(list_device_jobs),
        )
        .route(
            "/v1/devices/{device_id}/firmware/jobs/{job_id}",
            get(read_job),
        )
        .route(
            "/v1/devices/{device_id}/firmware/jobs/{job_id}/cancel",
            post(cancel_job),
        )
        .route(
            "/v1/devices/{device_id}/firmware/next-job",
            get(agent_next_job),
        )
        .route(
            "/v1/devices/{device_id}/firmware/jobs/{job_id}/report",
            post(agent_report_job),
        )
        .route(
            "/v1/agent/devices/{device_id}/next-job",
            get(agent_next_job),
        )
        .route(
            "/v1/agent/devices/{device_id}/jobs/{job_id}",
            get(agent_read_job),
        )
        .route(
            "/v1/agent/devices/{device_id}/jobs/{job_id}/report",
            post(agent_report_job),
        )
        .route(
            "/v1/devices/{device_id}/commands",
            post(create_device_command).get(list_device_commands),
        )
        .route(
            "/v1/devices/{device_id}/commands/{command_id}/cancel",
            post(cancel_device_command),
        )
        .route(
            "/v1/agent/devices/{device_id}/next-command",
            get(agent_next_command),
        )
        .route(
            "/v1/agent/devices/{device_id}/commands/{command_id}/report",
            post(agent_report_command),
        )
        .route("/v1/rollouts", post(create_rollout).get(list_rollouts))
        .route("/v1/rollouts/{rollout_id}", get(get_rollout))
        .route("/v1/rollouts/{rollout_id}/promote", post(promote_rollout))
        .route("/v1/rollouts/{rollout_id}/pause", post(pause_rollout))
        .route("/v1/rollouts/{rollout_id}/resume", post(resume_rollout))
        .route("/v1/rollouts/{rollout_id}/abort", post(abort_rollout))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ));
    Ok(Router::new()
        .route("/health", get(health))
        .route("/v1/apps/android/latest", get(android_app_latest))
        .route("/v1/apps/android/download", get(android_app_download))
        .route("/v1/public/firmware/latest", get(public_firmware_latest))
        .route(
            "/v1/public/firmware/download",
            get(public_firmware_download),
        )
        .route(
            "/v1/public/firmware/bootstrap-agent",
            get(public_firmware_bootstrap_agent),
        )
        .merge(protected)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .layer(middleware::from_fn(security_headers))
        .with_state(state))
}

async fn security_headers(req: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

pub async fn run(config: Config, bind: SocketAddr) -> Result<()> {
    let root = config.root.clone();
    let app = build_router(config)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    eprintln!(
        "doso_ota_release_listening bind={bind} root={}",
        root.display()
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn health(State(state): State<AppState>) -> Response {
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "service": "doso-ota-release",
            "version": env!("CARGO_PKG_VERSION"),
            "ready": true,
            "rolloutAutoDispatch": state.config.rollout_auto_dispatch
        })),
    )
        .into_response()
}

fn validate_channel(channel: &str) -> Result<&str> {
    let c = channel.trim();
    ensure!(
        !c.is_empty()
            && c.len() <= 32
            && c.chars().all(|ch| ch.is_ascii_lowercase()
                || ch.is_ascii_digit()
                || matches!(ch, '-' | '_')),
        "channel_invalid"
    );
    Ok(c)
}

fn android_app_release_path(root: &FsPath, channel: &str) -> PathBuf {
    root.join("apps")
        .join("android")
        .join(channel)
        .join("latest.json")
}

fn load_android_app_release(
    root: &FsPath,
    channel: &str,
) -> Result<Option<AndroidAppReleaseTemplate>> {
    let path = android_app_release_path(root, channel);
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(&path)?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn persist_android_app_release(root: &FsPath, release: &AndroidAppReleaseTemplate) -> Result<()> {
    atomic_write_json(&android_app_release_path(root, &release.channel), release)
}

async fn android_app_latest(
    State(state): State<AppState>,
    Query(query): Query<AndroidAppLatestQuery>,
) -> Response {
    let channel = match validate_channel(&query.channel) {
        Ok(c) => c.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let release = match load_android_app_release(&state.config.root, &channel) {
        Ok(Some(rel)) => rel,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "app_release_not_found"),
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let download_url = if let Some(base) = state
        .config
        .app_download_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let base = base.trim_end_matches('/');
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("channel", &release.channel)
            .append_pair("version_code", &release.version_code.to_string())
            .finish();
        format!("{base}/v1/apps/android/download?{query}")
    } else {
        match oss_signed_url(&state.config, &release.object_key, now_ms() / 1000) {
            Ok(url) => url,
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        }
    };
    let update_available = release.version_code > query.version_code;
    let force_update =
        update_available && (release.mandatory || query.version_code < release.min_supported_code);
    (
        StatusCode::OK,
        Json(AndroidAppLatestResponse {
            channel: release.channel,
            version_name: release.version_name,
            version_code: release.version_code,
            min_supported_code: release.min_supported_code,
            mandatory: release.mandatory,
            update_available,
            force_update,
            changelog: release.changelog,
            apk_sha256: release.apk_sha256,
            apk_size_bytes: release.apk_size_bytes,
            download_url,
            published_at_ms: release.published_at_ms,
        }),
    )
        .into_response()
}

fn safe_apk_filename(version_name: &str, version_code: u64) -> String {
    let sanitized: String = version_name
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    let ver = if sanitized.is_empty() {
        "latest"
    } else {
        &sanitized
    };
    format!("doso-{ver}-vc{version_code}.apk")
}

async fn android_app_download(
    method: Method,
    State(state): State<AppState>,
    Query(query): Query<AndroidAppDownloadQuery>,
) -> Response {
    let channel = match validate_channel(&query.channel) {
        Ok(c) => c.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let release = match load_android_app_release(&state.config.root, &channel) {
        Ok(Some(rel)) => rel,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "app_release_not_found"),
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    if query
        .version_code
        .is_some_and(|vc| vc != release.version_code)
    {
        return error_response(StatusCode::NOT_FOUND, "app_release_not_found");
    }
    if let Some(prefix) = state
        .config
        .app_download_accel_prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sign_method = if method == Method::HEAD {
            "HEAD"
        } else {
            "GET"
        };
        let signed_query = match oss_signed_query(
            &state.config,
            sign_method,
            &release.object_key,
            now_ms() / 1000,
        ) {
            Ok(q) => q,
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        };
        let accel = format!(
            "{}/{}?{signed_query}",
            prefix.trim_end_matches('/'),
            release.object_key.trim_start_matches('/')
        );
        let filename = safe_apk_filename(&release.version_name, release.version_code);
        let disposition = format!("attachment; filename=\"{filename}\"");
        return Response::builder()
            .status(StatusCode::OK)
            .header("X-Accel-Redirect", accel)
            .header(
                header::CONTENT_TYPE,
                "application/vnd.android.package-archive",
            )
            .header(header::CONTENT_DISPOSITION, disposition)
            .body(axum::body::Body::empty())
            .unwrap_or_else(|e| error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()));
    }
    let download_url = match oss_signed_url(&state.config, &release.object_key, now_ms() / 1000) {
        Ok(url) => url,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, download_url)
        .body(axum::body::Body::empty())
        .unwrap_or_else(|e| error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

async fn publish_android_app_release(
    State(state): State<AppState>,
    Json(req): Json<AndroidAppPublishRequest>,
) -> Response {
    let channel = match validate_channel(&req.channel) {
        Ok(c) => c.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    if req.version_name.trim().is_empty()
        || req.version_code == 0
        || req.apk_size_bytes == 0
        || req.object_key.trim().is_empty()
        || req.apk_sha256.len() != 64
        || !req.apk_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return error_response(StatusCode::BAD_REQUEST, "app_release_invalid");
    }
    let template = AndroidAppReleaseTemplate {
        channel,
        version_name: req.version_name.trim().to_string(),
        version_code: req.version_code,
        min_supported_code: req.min_supported_code,
        mandatory: req.mandatory,
        changelog: req.changelog,
        apk_sha256: req.apk_sha256.to_ascii_lowercase(),
        apk_size_bytes: req.apk_size_bytes,
        object_key: req.object_key.trim_start_matches('/').to_string(),
        published_at_ms: now_ms(),
    };
    if let Err(error) = persist_android_app_release(&state.config.root, &template) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (StatusCode::OK, Json(template)).into_response()
}

fn load_all_android_app_releases(root: &FsPath) -> Result<Vec<AndroidAppReleaseSummary>> {
    let base_dir = root.join("apps").join("android");
    if !base_dir.exists() {
        return Ok(Vec::new());
    }
    let mut by_key: BTreeMap<(String, u64, String), AndroidAppReleaseSummary> = BTreeMap::new();
    for channel_entry in fs::read_dir(&base_dir)? {
        let channel_entry = channel_entry?;
        let channel_name = channel_entry.file_name();
        if channel_name.to_string_lossy().starts_with('.') {
            continue;
        }
        let channel_path = channel_entry.path();
        if !channel_path.is_dir() {
            continue;
        }
        for file_entry in fs::read_dir(&channel_path)? {
            let file_entry = file_entry?;
            let fname = file_entry.file_name();
            if fname.to_string_lossy().starts_with('.') {
                continue;
            }
            let path = file_entry.path();
            if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(tpl) = serde_json::from_slice::<AndroidAppReleaseTemplate>(&bytes) else {
                continue;
            };
            let object_key = tpl.object_key.trim().trim_start_matches('/').to_string();
            if object_key.is_empty() {
                continue;
            }
            let channel = if tpl.channel.trim().is_empty() {
                channel_name.to_string_lossy().into_owned()
            } else {
                tpl.channel.trim().to_string()
            };
            let dedup_key = (channel.clone(), tpl.version_code, object_key.clone());
            let candidate = AndroidAppReleaseSummary {
                channel,
                version_name: tpl.version_name,
                version_code: tpl.version_code,
                object_key,
                sha256: tpl.apk_sha256.to_ascii_lowercase(),
                published_at_ms: tpl.published_at_ms,
            };
            by_key
                .entry(dedup_key)
                .and_modify(|existing| {
                    if candidate.published_at_ms > existing.published_at_ms {
                        *existing = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
    }
    let mut releases: Vec<AndroidAppReleaseSummary> = by_key.into_values().collect();
    releases.sort_by(|a, b| {
        a.channel
            .cmp(&b.channel)
            .then_with(|| b.version_code.cmp(&a.version_code))
            .then_with(|| b.published_at_ms.cmp(&a.published_at_ms))
            .then_with(|| a.object_key.cmp(&b.object_key))
    });
    Ok(releases)
}

async fn list_android_app_releases(State(state): State<AppState>) -> Response {
    match load_all_android_app_releases(&state.config.root) {
        Ok(releases) => (
            StatusCode::OK,
            Json(AndroidAppReleasesResponse { releases }),
        )
            .into_response(),
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

fn validate_public_selector(raw: Option<&str>, default_val: &str, code: &str) -> Result<String> {
    let val = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_val);
    ensure!(
        !val.is_empty()
            && val.len() <= 64
            && !val.contains("..")
            && !val.chars().any(|c| c.is_control()),
        "{code}"
    );
    Ok(val.to_string())
}

fn safe_firmware_filename(release_id: &str, component: Option<&str>) -> String {
    let sanitize = |s: &str| -> String {
        let out: String = s
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            .collect();
        if out.is_empty() {
            "firmware".into()
        } else {
            out
        }
    };
    let rel = sanitize(release_id);
    match component {
        Some(comp) => format!("doso-{rel}-{}.tar.gz", sanitize(comp)),
        None => format!("doso-{rel}.tar.gz"),
    }
}

fn public_firmware_download_url(
    config: &Config,
    release_id: &str,
    component: Option<&str>,
    object_key: &str,
    now_secs: i64,
) -> Result<String> {
    if let Some(base) = config
        .app_download_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let base = base.trim_end_matches('/');
        let mut ser = form_urlencoded::Serializer::new(String::new());
        ser.append_pair("release_id", release_id);
        if let Some(comp) = component {
            ser.append_pair("component", comp);
        }
        return Ok(format!(
            "{base}/v1/public/firmware/download?{}",
            ser.finish()
        ));
    }
    oss_signed_url(config, object_key, now_secs)
}

fn public_canonical_manifest_url(
    config: &Config,
    release_id: &str,
    component: Option<&str>,
) -> String {
    let base = config
        .app_download_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("https://"))
        .unwrap_or("https://api.dosorobotics.com/ota")
        .trim_end_matches('/');
    let mut ser = form_urlencoded::Serializer::new(String::new());
    ser.append_pair("release_id", release_id);
    if let Some(comp) = component {
        ser.append_pair("component", comp);
    }
    format!("{base}/v1/public/firmware/download?{}", ser.finish())
}

fn build_public_signed_envelope(
    config: &Config,
    signing_key: &SigningKey,
    mut template: ReleaseTemplate,
    now_ms: i64,
    target_hardware_revision: &str,
) -> Result<(ManifestEnvelope, i64)> {
    ensure!(
        doso_ota::is_public_direct_ota_allowed(&template.manifest),
        "public_firmware_not_allowed"
    );
    if doso_ota::is_universal_hardware_revision(&template.manifest.hardware_revision) {
        template.manifest.hardware_revision = target_hardware_revision.to_string();
    }
    let template_ttl_ms = template
        .manifest
        .expires_at_ms
        .saturating_sub(template.manifest.issued_at_ms);
    let ttl_ms = template_ttl_ms.clamp(
        PUBLIC_OFFLINE_MANIFEST_TTL_MS,
        MAX_PUBLIC_OFFLINE_MANIFEST_TTL_MS,
    );
    let expires_at_ms = now_ms.saturating_add(ttl_ms);
    template.manifest.issued_at_ms = now_ms.saturating_sub(MANIFEST_CLOCK_SKEW_LEEWAY_MS);
    template.manifest.expires_at_ms = expires_at_ms;
    template.manifest.key_id = config.signing_key_id.clone();

    let release_id = template.manifest.release_id.clone();
    if template.manifest.artifact_type == ArtifactType::ReleaseBundle {
        template.manifest.artifact_url.clear();
        for item in &mut template.manifest.bundle_items {
            item.artifact_url =
                public_canonical_manifest_url(config, &release_id, Some(&item.component));
            item.delta = None;
        }
    } else {
        template.manifest.artifact_url = public_canonical_manifest_url(config, &release_id, None);
        template.manifest.delta = None;
    }

    let envelope = sign_manifest(&template.manifest, signing_key)?;
    Ok((envelope, expires_at_ms))
}

fn load_public_eligible_templates(
    root: &FsPath,
    model: &str,
    hardware_revision: &str,
) -> Result<Vec<ReleaseTemplate>> {
    let mut output = Vec::new();
    let releases_dir = root.join("releases");
    if !releases_dir.exists() {
        return Ok(output);
    }
    for entry in fs::read_dir(releases_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path().join("manifest.template.json");
        if !path.is_file() {
            continue;
        }
        let template: ReleaseTemplate = serde_json::from_slice(&fs::read(path)?)?;
        if template.status.is_active()
            && doso_ota::is_public_direct_ota_allowed(&template.manifest)
            && template.manifest.model == model
            && doso_ota::hardware_revision_matches(
                &template.manifest.hardware_revision,
                hardware_revision,
            )
        {
            output.push(template);
        }
    }
    output.sort_by(|a, b| {
        b.manifest
            .sequence
            .cmp(&a.manifest.sequence)
            .then_with(|| a.manifest.release_id.cmp(&b.manifest.release_id))
    });
    Ok(output)
}

async fn public_firmware_latest(
    State(state): State<AppState>,
    Query(query): Query<PublicFirmwareLatestQuery>,
) -> Response {
    let model =
        match validate_public_selector(query.model.as_deref(), "THUNDER 01", "model_invalid") {
            Ok(v) => v,
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
        };
    let hardware_revision = match validate_public_selector(
        query.hardware_revision.as_deref(),
        "arm64-universal",
        "hardware_revision_invalid",
    ) {
        Ok(v) => v,
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let requested_release_id = match query
        .release_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_release_id(raw) {
            Ok(id) => Some(id.to_string()),
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
        },
        None => None,
    };
    let requested_component = match query
        .component
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match doso_ota::validate_component_name(raw) {
            Ok(()) => Some(raw.to_string()),
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
        },
        None => None,
    };

    let eligible =
        match load_public_eligible_templates(&state.config.root, &model, &hardware_revision) {
            Ok(list) => list,
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        };
    if let Some(ref target_id) = requested_release_id
        && !eligible
            .iter()
            .any(|tpl| tpl.manifest.release_id == *target_id)
        && let Ok(tpl) = load_release_template(&state.config.root, target_id)
        && doso_ota::is_public_direct_ota_allowed(&tpl.manifest)
        && !tpl.status.is_active()
    {
        let status = if tpl.status == ReleaseStatus::Revoked {
            StatusCode::GONE
        } else {
            StatusCode::CONFLICT
        };
        return error_response(status, tpl.status.error_code());
    }
    if eligible.is_empty() {
        return error_response(StatusCode::NOT_FOUND, "public_firmware_not_found");
    }

    let selected = if let Some(ref target_id) = requested_release_id {
        match eligible
            .iter()
            .find(|tpl| tpl.manifest.release_id == *target_id)
            .cloned()
        {
            Some(tpl) => tpl,
            None => return error_response(StatusCode::NOT_FOUND, "public_firmware_not_found"),
        }
    } else if let Some(ref target_comp) = requested_component {
        match eligible
            .iter()
            .find(|tpl| {
                tpl.manifest.effective_component() == Some(target_comp.as_str())
                    || (target_comp == "bundle"
                        && tpl.manifest.artifact_type == ArtifactType::ReleaseBundle)
            })
            .cloned()
        {
            Some(tpl) => tpl,
            None => return error_response(StatusCode::NOT_FOUND, "public_firmware_not_found"),
        }
    } else {
        eligible
            .iter()
            .find(|tpl| tpl.manifest.artifact_type == ArtifactType::ReleaseBundle)
            .or_else(|| {
                eligible.iter().find(|tpl| {
                    tpl.manifest.artifact_type == ArtifactType::BrainstemRelease
                        || (tpl.manifest.artifact_type == ArtifactType::ComponentRelease
                            && tpl.manifest.effective_component() == Some("brainstem"))
                })
            })
            .or_else(|| eligible.first())
            .cloned()
            .expect("eligible is non-empty")
    };

    let available_releases: Vec<ReleaseSummary> =
        eligible.iter().map(summary_from_template).collect();
    let release_summary = summary_from_template(&selected);
    let now = now_ms();
    let now_secs = now / 1000;

    let mut artifacts = Vec::new();
    let download_url = if selected.manifest.artifact_type == ArtifactType::ReleaseBundle {
        for item in &selected.manifest.bundle_items {
            let Some(key) = selected.bundle_object_keys.get(&item.component) else {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "bundle_object_key_missing",
                );
            };
            let url = match public_firmware_download_url(
                &state.config,
                &selected.manifest.release_id,
                Some(&item.component),
                key,
                now_secs,
            ) {
                Ok(u) => u,
                Err(error) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
                }
            };
            artifacts.push(PublicFirmwareArtifact {
                component: Some(item.component.clone()),
                artifact_type: item.artifact_type.or_else(|| {
                    if item.is_policy_package() {
                        Some(ArtifactType::PolicyPackage)
                    } else if item.component == "brainstem" {
                        Some(ArtifactType::BrainstemRelease)
                    } else {
                        Some(ArtifactType::ComponentRelease)
                    }
                }),
                policy_slot: item.policy_slot.clone(),
                version: item.version.clone(),
                artifact_size_bytes: item.artifact_size_bytes,
                artifact_sha256: item.artifact_sha256.clone(),
                download_url: url,
            });
        }
        None
    } else {
        let url = match public_firmware_download_url(
            &state.config,
            &selected.manifest.release_id,
            None,
            &selected.object_key,
            now_secs,
        ) {
            Ok(u) => u,
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        };
        artifacts.push(PublicFirmwareArtifact {
            component: selected.manifest.component.clone(),
            artifact_type: Some(selected.manifest.artifact_type),
            policy_slot: selected.manifest.policy_slot.clone(),
            version: selected.manifest.version.clone(),
            artifact_size_bytes: selected.manifest.artifact_size_bytes,
            artifact_sha256: selected.manifest.artifact_sha256.clone(),
            download_url: url.clone(),
        });
        Some(url)
    };

    let (manifest_envelope, manifest_expires_at_ms) = match build_public_signed_envelope(
        &state.config,
        &state.signing_key,
        selected,
        now,
        &hardware_revision,
    ) {
        Ok(res) => res,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };

    let bootstrap_agent = load_public_bootstrap_agent(&state, now_secs);

    let mut resp = (
        StatusCode::OK,
        Json(PublicFirmwareLatestResponse {
            release: release_summary,
            manifest: manifest_envelope,
            manifest_expires_at_ms,
            download_url,
            artifacts,
            available_releases,
            bootstrap_agent,
        }),
    )
        .into_response();
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        header::HeaderValue::from_static("*"),
    );
    resp
}

async fn public_firmware_download(
    method: Method,
    State(state): State<AppState>,
    Query(query): Query<PublicFirmwareDownloadQuery>,
) -> Response {
    let release_id = match validate_release_id(&query.release_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let component = match query
        .component
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match doso_ota::validate_component_name(raw) {
            Ok(()) => Some(raw.to_string()),
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
        },
        None => None,
    };

    let template = match load_release_template(&state.config.root, &release_id) {
        Ok(tpl) => tpl,
        Err(_) => return error_response(StatusCode::NOT_FOUND, "public_firmware_not_found"),
    };
    if !doso_ota::is_public_direct_ota_allowed(&template.manifest) {
        return error_response(StatusCode::NOT_FOUND, "public_firmware_not_found");
    }
    if !template.status.is_active() {
        let status = if template.status == ReleaseStatus::Revoked {
            StatusCode::GONE
        } else {
            StatusCode::CONFLICT
        };
        return error_response(status, template.status.error_code());
    }

    let object_key = if template.manifest.artifact_type == ArtifactType::ReleaseBundle {
        let Some(ref comp) = component else {
            return error_response(StatusCode::BAD_REQUEST, "bundle_component_required");
        };
        if doso_ota::is_admin_only_component(comp) {
            return error_response(StatusCode::NOT_FOUND, "public_firmware_not_found");
        }
        match template.bundle_object_keys.get(comp) {
            Some(key) if !key.trim().is_empty() => key.clone(),
            _ => return error_response(StatusCode::NOT_FOUND, "public_firmware_not_found"),
        }
    } else {
        if let Some(ref comp) = component
            && template.manifest.effective_component() != Some(comp.as_str())
        {
            return error_response(StatusCode::NOT_FOUND, "public_firmware_not_found");
        }
        if template.object_key.trim().is_empty() {
            return error_response(StatusCode::NOT_FOUND, "public_firmware_not_found");
        }
        template.object_key.clone()
    };

    if let Some(prefix) = state
        .config
        .app_download_accel_prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sign_method = if method == Method::HEAD {
            "HEAD"
        } else {
            "GET"
        };
        let signed_query =
            match oss_signed_query(&state.config, sign_method, &object_key, now_ms() / 1000) {
                Ok(q) => q,
                Err(error) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
                }
            };
        let accel = format!(
            "{}/{}?{signed_query}",
            prefix.trim_end_matches('/'),
            object_key.trim_start_matches('/')
        );
        let filename = safe_firmware_filename(&release_id, component.as_deref());
        let disposition = format!("attachment; filename=\"{filename}\"");
        return Response::builder()
            .status(StatusCode::OK)
            .header("X-Accel-Redirect", accel)
            .header(header::CONTENT_TYPE, "application/gzip")
            .header(header::CONTENT_DISPOSITION, disposition)
            .body(axum::body::Body::empty())
            .unwrap_or_else(|e| error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()));
    }

    let download_url = match oss_signed_url(&state.config, &object_key, now_ms() / 1000) {
        Ok(url) => url,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, download_url)
        .body(axum::body::Body::empty())
        .unwrap_or_else(|e| error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

fn load_bootstrap_agent_template(root: &FsPath) -> Option<BootstrapAgentTemplate> {
    let path = root.join("bootstrap").join("ota-agent.json");
    let bytes = fs::read(path).ok()?;
    let tpl: BootstrapAgentTemplate = serde_json::from_slice(&bytes).ok()?;
    if tpl.version.trim().is_empty()
        || tpl.arch.trim().is_empty()
        || tpl.size_bytes == 0
        || tpl.sha256.len() != 64
        || tpl.object_key.trim().is_empty()
    {
        return None;
    }
    Some(tpl)
}

fn load_public_bootstrap_agent(state: &AppState, now_secs: i64) -> Option<PublicBootstrapAgent> {
    let tpl = load_bootstrap_agent_template(&state.config.root)?;
    let verify_key_pem = state
        .signing_key
        .verifying_key()
        .to_public_key_pem(Default::default())
        .ok()?;
    let download_url = if let Some(base) = state
        .config
        .app_download_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("https://"))
    {
        format!(
            "{}/v1/public/firmware/bootstrap-agent",
            base.trim_end_matches('/')
        )
    } else {
        oss_signed_url(&state.config, &tpl.object_key, now_secs).ok()?
    };
    Some(PublicBootstrapAgent {
        version: tpl.version,
        arch: tpl.arch,
        size_bytes: tpl.size_bytes,
        sha256: tpl.sha256.to_ascii_lowercase(),
        download_url,
        verify_key_pem,
    })
}

async fn public_firmware_bootstrap_agent(
    method: Method,
    State(state): State<AppState>,
) -> Response {
    let Some(tpl) = load_bootstrap_agent_template(&state.config.root) else {
        return error_response(StatusCode::NOT_FOUND, "bootstrap_agent_not_found");
    };
    if let Some(prefix) = state
        .config
        .app_download_accel_prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sign_method = if method == Method::HEAD {
            "HEAD"
        } else {
            "GET"
        };
        let signed_query =
            match oss_signed_query(&state.config, sign_method, &tpl.object_key, now_ms() / 1000) {
                Ok(q) => q,
                Err(error) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
                }
            };
        let accel = format!(
            "{}/{}?{signed_query}",
            prefix.trim_end_matches('/'),
            tpl.object_key.trim_start_matches('/')
        );
        return Response::builder()
            .status(StatusCode::OK)
            .header("X-Accel-Redirect", accel)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"doso-ota\"",
            )
            .body(axum::body::Body::empty())
            .unwrap_or_else(|e| error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()));
    }
    let download_url = match oss_signed_url(&state.config, &tpl.object_key, now_ms() / 1000) {
        Ok(url) => url,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, download_url)
        .body(axum::body::Body::empty())
        .unwrap_or_else(|e| error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

pub(crate) fn validate_device_id(device_id: &str) -> Result<&str> {
    let id = device_id.trim();
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && !id.starts_with('.')
            && !id.contains("..")
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "device_id_invalid"
    );
    Ok(id)
}

fn device_status_path(root: &FsPath, device_id: &str) -> PathBuf {
    root.join("status").join(format!("{device_id}.json"))
}

fn persist_device_status(root: &FsPath, record: &DeviceStatusRecord) -> Result<()> {
    atomic_write_json(&device_status_path(root, &record.device_id), record)
}

fn load_device_status(root: &FsPath, device_id: &str) -> Result<Option<DeviceStatusRecord>> {
    let path = device_status_path(root, device_id);
    if !path.is_file() {
        return Ok(None);
    }
    let mut rec: DeviceStatusRecord = serde_json::from_slice(&fs::read(&path)?)?;
    rec.last_seen_age_ms = Some(now_ms().saturating_sub(rec.reported_at_ms).max(0));
    Ok(Some(rec))
}

async fn agent_report_device_status(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Json(report): Json<DeviceStatusReportRequest>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    match lookup_enabled_device(&state.config.root, &state.config.device_registry, &clean_id) {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "device_not_found"),
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
    let local_job = report.local_job.map(|mut lj| {
        lj.error = lj
            .error
            .as_deref()
            .map(|err| redact_and_truncate_text(err, MAX_PHASE_EVENT_MESSAGE_BYTES))
            .filter(|s| !s.is_empty());
        lj
    });
    let record = DeviceStatusRecord {
        device_id: clean_id,
        reported_at_ms: now_ms(),
        last_seen_age_ms: Some(0),
        boot_id: report.boot_id,
        firmware_version: report.firmware_version,
        release_id: report.release_id,
        brainstem_ready: report.brainstem_ready,
        strategy_ready: report.strategy_ready,
        can_read_only: report.can_read_only,
        active_profile: report.active_profile,
        slots: report.slots,
        policies: report.policies,
        rt_loop: report.rt_loop,
        agent_version: report.agent_version,
        agent_git_sha: report.agent_git_sha,
        safety: report.safety,
        local_job,
    };
    if let Err(error) = persist_device_status(&state.config.root, &record) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (StatusCode::OK, Json(record)).into_response()
}

async fn read_device_status(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    match load_device_status(&state.config.root, &clean_id) {
        Ok(Some(rec)) => (StatusCode::OK, Json(rec)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "device_status_not_found"),
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

async fn list_device_statuses(State(state): State<AppState>) -> Response {
    let directory = state.config.root.join("status");
    let mut items = Vec::new();
    if directory.exists() {
        let entries = match fs::read_dir(&directory) {
            Ok(e) => e,
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        };
        let now = now_ms();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            if let Ok(bytes) = fs::read(&path)
                && let Ok(mut rec) = serde_json::from_slice::<DeviceStatusRecord>(&bytes)
            {
                rec.last_seen_age_ms = Some(now.saturating_sub(rec.reported_at_ms).max(0));
                items.push(rec);
            }
        }
    }
    items.sort_by(|a, b| a.device_id.cmp(&b.device_id));
    (StatusCode::OK, Json(items)).into_response()
}

fn summary_from_template(template: &ReleaseTemplate) -> ReleaseSummary {
    let manifest = &template.manifest;
    let total_size = if manifest.artifact_type == ArtifactType::ReleaseBundle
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
    let bundle_items = manifest
        .bundle_items
        .iter()
        .map(|item| ReleaseBundleItemSummary {
            component: item.component.clone(),
            version: item.version.clone(),
            artifact_type: item.artifact_type.or_else(|| {
                if item.is_policy_package() {
                    Some(ArtifactType::PolicyPackage)
                } else if item.component == "brainstem" {
                    Some(ArtifactType::BrainstemRelease)
                } else {
                    Some(ArtifactType::ComponentRelease)
                }
            }),
            policy_slot: item.policy_slot.clone(),
            artifact_size_bytes: item.artifact_size_bytes,
            requires: item.requires.clone(),
        })
        .collect();
    ReleaseSummary {
        release_id: manifest.release_id.clone(),
        version: manifest.version.clone(),
        sequence: manifest.sequence,
        channel: manifest.channel.clone(),
        model: manifest.model.clone(),
        hardware_revision: manifest.hardware_revision.clone(),
        artifact_size_bytes: total_size,
        artifact_sha256: manifest.artifact_sha256.clone(),
        artifact_type: manifest.artifact_type,
        policy_slot: manifest.policy_slot.clone(),
        component: manifest.component.clone(),
        min_app_version: manifest.min_app_version.clone(),
        requires: manifest.requires.clone(),
        bundle_items,
        changelog: template.changelog.clone(),
        published_at_ms: template.published_at_ms,
        status: template.status,
        status_reason: template.status_reason.clone(),
        status_updated_at_ms: template.status_updated_at_ms,
        object_key: None,
        bundle_object_keys: Vec::new(),
    }
}

fn summary_with_object_keys(template: &ReleaseTemplate) -> ReleaseSummary {
    let mut summary = summary_from_template(template);
    let clean_obj = template.object_key.trim().trim_start_matches('/');
    if !clean_obj.is_empty() {
        summary.object_key = Some(clean_obj.to_string());
    }
    let mut bundle_keys = BTreeSet::new();
    for val in template.bundle_object_keys.values() {
        let clean = val.trim().trim_start_matches('/');
        if !clean.is_empty() {
            bundle_keys.insert(clean.to_string());
        }
    }
    if let Some(delta_key) = template.delta_object_key.as_deref() {
        let clean = delta_key.trim().trim_start_matches('/');
        if !clean.is_empty() {
            bundle_keys.insert(clean.to_string());
        }
    }
    summary.bundle_object_keys = bundle_keys.into_iter().collect();
    summary
}

fn normalize_requires_map(raw: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
    let mut normalized = BTreeMap::new();
    for (dep, ver) in raw {
        let clean_dep = dep.trim();
        doso_ota::validate_component_name(clean_dep)?;
        let clean_ver = doso_ota::validate_semver(ver)?;
        normalized.insert(clean_dep.to_string(), clean_ver);
    }
    Ok(normalized)
}

fn normalize_optional_semver(raw: Option<String>, err_code: &str) -> Result<Option<String>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let clean = doso_ota::validate_semver(trimmed).map_err(|_| anyhow::anyhow!("{err_code}"))?;
    Ok(Some(clean))
}

fn order_bundle_items(items: Vec<BundleItem>) -> Result<Vec<BundleItem>> {
    let n = items.len();
    let mut index_by_comp: HashMap<String, usize> = HashMap::with_capacity(n);
    for (idx, item) in items.iter().enumerate() {
        index_by_comp.insert(item.component.clone(), idx);
    }
    let kind_priority = |item: &BundleItem| -> u8 {
        if item.component == "brainstem"
            || item.artifact_type == Some(ArtifactType::BrainstemRelease)
        {
            0
        } else if item.is_policy_package() {
            2
        } else {
            1
        }
    };

    let mut indegree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (idx, item) in items.iter().enumerate() {
        for dep in item.requires.keys() {
            if let Some(&dep_idx) = index_by_comp.get(dep) {
                ensure!(dep_idx != idx, "bundle_dependency_cycle");
                dependents[dep_idx].push(idx);
                indegree[idx] += 1;
            }
        }
    }

    let mut visited = vec![false; n];
    let mut order = Vec::with_capacity(n);
    for _ in 0..n {
        let next = (0..n)
            .filter(|&i| !visited[i] && indegree[i] == 0)
            .min_by_key(|&i| (kind_priority(&items[i]), i));
        let Some(chosen) = next else {
            anyhow::bail!("bundle_dependency_cycle");
        };
        visited[chosen] = true;
        order.push(chosen);
        for &dep_of in &dependents[chosen] {
            indegree[dep_of] = indegree[dep_of].saturating_sub(1);
        }
    }

    let mut slots: Vec<Option<BundleItem>> = items.into_iter().map(Some).collect();
    let mut sorted = Vec::with_capacity(n);
    for idx in order {
        if let Some(item) = slots[idx].take() {
            sorted.push(item);
        }
    }
    Ok(sorted)
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_oss_object_key(raw: &str) -> Result<String> {
    let key = raw.trim().trim_start_matches('/');
    ensure!(
        !key.is_empty()
            && key.len() <= 512
            && !key.contains("..")
            && !key.contains('?')
            && !key.contains('#')
            && !key.contains('\\')
            && !key.chars().any(|c| c.is_control()),
        "oss_object_key_invalid"
    );
    Ok(key.to_string())
}

fn validate_and_normalize_release_template(
    mut template: ReleaseTemplate,
    config: &Config,
) -> Result<ReleaseTemplate> {
    let clean_id = validate_release_id(&template.manifest.release_id)?.to_string();
    template.manifest.release_id = clean_id;

    ensure!(
        template.manifest.manifest_version == 1,
        "manifest_version_unsupported"
    );
    ensure!(
        matches!(template.manifest.channel.as_str(), "dev" | "qa" | "stable"),
        "release_channel_invalid"
    );
    ensure!(template.manifest.sequence > 0, "release_sequence_invalid");
    ensure!(
        !template.manifest.version.trim().is_empty()
            && !template.manifest.model.trim().is_empty()
            && !template.manifest.hardware_revision.trim().is_empty()
            && !template
                .manifest
                .minimum_bootloader_version
                .trim()
                .is_empty()
            && !template
                .manifest
                .minimum_brainstem_version
                .trim()
                .is_empty(),
        "release_metadata_invalid"
    );
    ensure!(
        template.manifest.rollback_policy.mode == "automatic"
            && template.manifest.rollback_policy.health_timeout_ms > 0,
        "rollback_policy_invalid"
    );
    template.manifest.min_app_version = normalize_optional_semver(
        template.manifest.min_app_version.take(),
        "min_app_version_invalid",
    )?;
    template.manifest.requires = normalize_requires_map(&template.manifest.requires)?;
    if template.manifest.key_id.trim().is_empty() {
        template.manifest.key_id = config.signing_key_id.clone();
    }

    match template.manifest.artifact_type {
        ArtifactType::ReleaseBundle => {
            ensure!(
                !template.manifest.bundle_items.is_empty(),
                "bundle_items_empty"
            );
            template.object_key.clear();
            let mut normalized_keys = BTreeMap::new();
            for (k, v) in &template.bundle_object_keys {
                normalized_keys.insert(k.trim().to_string(), validate_oss_object_key(v)?);
            }
            for item in &mut template.manifest.bundle_items {
                ensure!(
                    item.artifact_type != Some(ArtifactType::ReleaseBundle),
                    "bundle_nested_unsupported"
                );
                ensure!(
                    !item.component.trim().is_empty()
                        && item.component.trim() != "ota"
                        && !item.version.trim().is_empty()
                        && item.artifact_size_bytes > 0
                        && is_hex64(&item.artifact_sha256),
                    "bundle_item_invalid"
                );
                doso_ota::validate_component_name(item.component.trim())?;
                if item.is_policy_package() {
                    let slot = item.policy_slot.as_deref().context("policy_slot_missing")?;
                    doso_ota::validate_policy_slot(slot)?;
                    item.artifact_type = Some(ArtifactType::PolicyPackage);
                    item.policy_slot = Some(slot.trim().to_string());
                }
                item.requires = normalize_requires_map(&item.requires)?;
                item.artifact_sha256 = item.artifact_sha256.to_ascii_lowercase();
                let key = normalized_keys
                    .get(&item.component)
                    .context("bundle_object_key_missing")?;
                let _ = oss_signed_url(config, key, 1_700_000_000)?;
                if item.delta.is_some() {
                    let delta_key = normalized_keys
                        .get(&format!("{}:delta", item.component))
                        .context("bundle_delta_object_key_missing")?;
                    let _ = oss_signed_url(config, delta_key, 1_700_000_000)?;
                }
            }
            template.bundle_object_keys = normalized_keys;
        }
        ArtifactType::BrainstemRelease
        | ArtifactType::PolicyPackage
        | ArtifactType::ComponentRelease => {
            let key = validate_oss_object_key(&template.object_key)?;
            let _ = oss_signed_url(config, &key, 1_700_000_000)?;
            template.object_key = key;
            ensure!(
                template.manifest.artifact_size_bytes > 0
                    && is_hex64(&template.manifest.artifact_sha256),
                "release_artifact_invalid"
            );
            template.manifest.artifact_sha256 =
                template.manifest.artifact_sha256.to_ascii_lowercase();
            if template.manifest.artifact_type == ArtifactType::PolicyPackage {
                ensure!(
                    template
                        .manifest
                        .policy_slot
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                    "policy_slot_missing"
                );
            }
            if template.manifest.artifact_type == ArtifactType::ComponentRelease {
                let comp = template
                    .manifest
                    .component
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .context("component_invalid")?;
                doso_ota::validate_component_name(comp)
                    .map_err(|_| anyhow::anyhow!("component_invalid"))?;
                let comp_owned = comp.to_string();
                template.manifest.component = Some(comp_owned.clone());
                if let Some(raw_unit) = template.manifest.systemd_unit.take() {
                    let trimmed = raw_unit.trim();
                    if !trimmed.is_empty() {
                        doso_ota::validate_unit_name(trimmed)?;
                        template.manifest.systemd_unit = Some(trimmed.to_string());
                    }
                }
                if comp_owned == "ota" && template.manifest.systemd_unit.is_none() {
                    template.manifest.systemd_unit = Some(doso_ota::DEFAULT_OTA_UNIT.to_string());
                }
            }
        }
    }

    if let Some(delta_key) = template.delta_object_key.take() {
        let trimmed = delta_key.trim();
        if !trimmed.is_empty() {
            let normalized = validate_oss_object_key(trimmed)?;
            let _ = oss_signed_url(config, &normalized, 1_700_000_000)?;
            template.delta_object_key = Some(normalized);
        }
    }

    if let Some(raw_changelog) = template.changelog.take() {
        let trimmed = raw_changelog.trim();
        if !trimmed.is_empty() {
            ensure!(
                trimmed.len() <= 4096 && !trimmed.contains('\0'),
                "changelog_invalid"
            );
            template.changelog = Some(trimmed.to_string());
        }
    }

    ensure!(template.status.is_active(), "release_status_invalid");
    template.status_reason = None;
    template.status_updated_at_ms = None;

    Ok(template)
}

fn release_track_key(manifest: &Manifest) -> String {
    let model = manifest.model.trim();
    let channel = manifest.channel.trim().to_ascii_lowercase();
    match manifest.artifact_type {
        ArtifactType::BrainstemRelease => format!("{model}::{channel}::brainstem"),
        ArtifactType::ComponentRelease => format!(
            "{model}::{channel}::component:{}",
            manifest
                .component
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        ),
        ArtifactType::PolicyPackage => format!(
            "{model}::{channel}::policy:{}",
            manifest
                .policy_slot
                .as_deref()
                .unwrap_or("default")
                .trim()
                .to_ascii_lowercase()
        ),
        ArtifactType::ReleaseBundle => format!("{model}::{channel}::bundle"),
    }
}

fn max_sequence_for_track(root: &FsPath, track_key: &str) -> Result<u64> {
    let releases_dir = root.join("releases");
    if !releases_dir.exists() {
        return Ok(0);
    }
    let mut max_seq = 0u64;
    for entry in fs::read_dir(releases_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path().join("manifest.template.json");
        if !path.is_file() {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(existing) = serde_json::from_slice::<ReleaseTemplate>(&bytes)
            && release_track_key(&existing.manifest) == track_key
        {
            max_seq = max_seq.max(existing.manifest.sequence);
        }
    }
    Ok(max_seq)
}

fn sanitize_release_reason(raw: Option<String>) -> Result<Option<String>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    ensure!(!trimmed.contains('\0'), "release_reason_invalid");
    Ok(Some(redact_and_truncate_text(
        trimmed,
        MAX_RELEASE_REASON_BYTES,
    )))
}

/// Scrubs query parameters from HTTP(S) URLs (which may contain signed OSS credentials such as
/// `OSSAccessKeyId`/`Signature`), as well as `Bearer <tok>` and `OSS <ak>:<sig>` auth headers.
pub fn redact_sensitive_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &raw[i..];
        let lower_prefix_http = rest.len() >= 7 && rest[..7].eq_ignore_ascii_case("http://");
        let lower_prefix_https = rest.len() >= 8 && rest[..8].eq_ignore_ascii_case("https://");
        if lower_prefix_http || lower_prefix_https {
            let mut end = i;
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b' ' | b'\t' | b'\r' | b'\n' | b')' | b']' | b'"' | b'\'' | b'<' | b'>' | b','
                )
            {
                end += 1;
            }
            let url_slice = &raw[i..end];
            if let Some(q_idx) = url_slice.find('?') {
                out.push_str(&url_slice[..q_idx]);
                out.push_str("?<redacted>");
            } else {
                out.push_str(url_slice);
            }
            i = end;
            continue;
        }
        if rest.len() >= 7
            && rest[..7].eq_ignore_ascii_case("bearer ")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            out.push_str("Bearer <redacted>");
            let mut end = i + 7;
            while end < bytes.len() && bytes[end].is_ascii_whitespace() {
                end += 1;
            }
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b' ' | b'\t' | b'\r' | b'\n' | b')' | b']' | b'"' | b'\'' | b',' | b';'
                )
            {
                end += 1;
            }
            i = end;
            continue;
        }
        if rest.len() >= 4
            && rest[..4].eq_ignore_ascii_case("oss ")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut token_start = i + 4;
            while token_start < bytes.len() && bytes[token_start] == b' ' {
                token_start += 1;
            }
            let mut end = token_start;
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b' ' | b'\t' | b'\r' | b'\n' | b')' | b']' | b'"' | b'\'' | b',' | b';'
                )
            {
                end += 1;
            }
            if raw[token_start..end].contains(':') {
                out.push_str("OSS <redacted>");
                i = end;
                continue;
            }
        }
        let ch = rest.chars().next().expect("non-empty slice");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_and_truncate_text(raw: &str, max_bytes: usize) -> String {
    let redacted = redact_sensitive_text(raw);
    let trimmed = redacted.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    command::truncate_utf8(trimmed, max_bytes)
}

fn record_job_phase_event(
    job: &mut Job,
    at_ms: i64,
    bytes_downloaded: Option<u64>,
    current_version: Option<String>,
    message: Option<String>,
) {
    let event_msg = message
        .as_deref()
        .map(|m| redact_and_truncate_text(m, MAX_PHASE_EVENT_MESSAGE_BYTES))
        .filter(|m| !m.is_empty());
    let is_dup = job
        .phase_history
        .last()
        .is_some_and(|prev| prev.phase == job.phase && prev.message == event_msg);
    if is_dup {
        if let Some(last) = job.phase_history.last_mut() {
            last.at_ms = at_ms;
            if bytes_downloaded.is_some() {
                last.bytes_downloaded = bytes_downloaded;
            }
            if current_version.is_some() {
                last.current_version = current_version;
            }
        }
        return;
    }
    job.phase_history.push(JobPhaseEvent {
        phase: job.phase.clone(),
        at_ms,
        bytes_downloaded,
        current_version,
        message: event_msg,
    });
    if job.phase_history.len() > MAX_PHASE_HISTORY_EVENTS {
        let excess = job.phase_history.len() - MAX_PHASE_HISTORY_EVENTS;
        job.phase_history.drain(0..excess);
    }
}

async fn register_release(
    State(state): State<AppState>,
    Json(request): Json<ReleaseTemplate>,
) -> Response {
    let mut normalized = match validate_and_normalize_release_template(request, &state.config) {
        Ok(tpl) => tpl,
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let release_id = normalized.manifest.release_id.clone();
    let template_path = state
        .config
        .root
        .join("releases")
        .join(&release_id)
        .join("manifest.template.json");

    let _guard = state.releases_lock.lock().await;
    if template_path.is_file() {
        match fs::read(&template_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ReleaseTemplate>(&bytes).ok())
        {
            Some(existing) => {
                if !existing.status.is_active() {
                    return error_response(StatusCode::CONFLICT, existing.status.error_code());
                }
                let mut existing_cmp = existing.clone();
                let mut normalized_cmp = normalized.clone();
                existing_cmp.published_at_ms = None;
                existing_cmp.status_updated_at_ms = None;
                normalized_cmp.published_at_ms = None;
                normalized_cmp.status_updated_at_ms = None;
                if serde_json::to_value(&existing_cmp).ok()
                    == serde_json::to_value(&normalized_cmp).ok()
                {
                    return (StatusCode::OK, Json(summary_from_template(&existing)))
                        .into_response();
                }
                return error_response(StatusCode::CONFLICT, "release_already_exists");
            }
            None => return error_response(StatusCode::CONFLICT, "release_already_exists"),
        }
    }
    let track_key = release_track_key(&normalized.manifest);
    match max_sequence_for_track(&state.config.root, &track_key) {
        Ok(max_seq) if normalized.manifest.sequence <= max_seq => {
            return error_response(StatusCode::CONFLICT, "release_sequence_not_monotonic");
        }
        Ok(_) => {}
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
    if normalized.published_at_ms.is_none() {
        normalized.published_at_ms = Some(now_ms());
    }
    if let Err(error) = atomic_write_json(&template_path, &normalized) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (
        StatusCode::CREATED,
        Json(summary_from_template(&normalized)),
    )
        .into_response()
}

async fn pause_release(
    State(state): State<AppState>,
    Path(release_id): Path<String>,
    body: Option<Json<ReleaseLifecycleRequest>>,
) -> Response {
    let clean_id = match validate_release_id(&release_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let reason = match sanitize_release_reason(body.and_then(|Json(req)| req.reason)) {
        Ok(r) => r,
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let template_path = state
        .config
        .root
        .join("releases")
        .join(&clean_id)
        .join("manifest.template.json");

    let _rel_guard = state.releases_lock.lock().await;
    let mut template = match load_release_template(&state.config.root, &clean_id) {
        Ok(t) => t,
        Err(_) => return error_response(StatusCode::NOT_FOUND, "release_not_found"),
    };
    if template.status == ReleaseStatus::Revoked {
        return error_response(StatusCode::CONFLICT, "release_revoked");
    }
    let now = now_ms();
    template.status = ReleaseStatus::Paused;
    template.status_reason = reason.clone();
    template.status_updated_at_ms = Some(now);
    if let Err(error) = atomic_write_json(&template_path, &template) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }

    let pause_note = match reason {
        Some(ref r) => format!("release_paused: {r}"),
        None => "release_paused".to_string(),
    };
    let mut affected_rollout_ids = Vec::new();
    let mut rollouts = state.rollouts.lock().await;
    for rollout in rollouts.values_mut() {
        if rollout.release_id == clean_id && rollout.status == RolloutStatus::Active {
            rollout.status = RolloutStatus::PausedManual;
            rollout.circuit_open_reason = Some(pause_note.clone());
            rollout.updated_at_ms = now;
            if let Err(error) = persist_rollout(&state.config.root, rollout) {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
            affected_rollout_ids.push(rollout.rollout_id.clone());
        }
    }
    affected_rollout_ids.sort();
    (
        StatusCode::OK,
        Json(ReleaseLifecycleResponse {
            release: summary_with_object_keys(&template),
            affected_rollout_ids,
            cancelled_job_ids: Vec::new(),
        }),
    )
        .into_response()
}

async fn resume_release(State(state): State<AppState>, Path(release_id): Path<String>) -> Response {
    let clean_id = match validate_release_id(&release_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let template_path = state
        .config
        .root
        .join("releases")
        .join(&clean_id)
        .join("manifest.template.json");

    let _rel_guard = state.releases_lock.lock().await;
    let mut template = match load_release_template(&state.config.root, &clean_id) {
        Ok(t) => t,
        Err(_) => return error_response(StatusCode::NOT_FOUND, "release_not_found"),
    };
    if template.status == ReleaseStatus::Revoked {
        return error_response(StatusCode::CONFLICT, "release_revoked");
    }
    let now = now_ms();
    template.status = ReleaseStatus::Active;
    template.status_reason = None;
    template.status_updated_at_ms = Some(now);
    if let Err(error) = atomic_write_json(&template_path, &template) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (
        StatusCode::OK,
        Json(ReleaseLifecycleResponse {
            release: summary_with_object_keys(&template),
            affected_rollout_ids: Vec::new(),
            cancelled_job_ids: Vec::new(),
        }),
    )
        .into_response()
}

async fn revoke_release(
    State(state): State<AppState>,
    Path(release_id): Path<String>,
    body: Option<Json<ReleaseLifecycleRequest>>,
) -> Response {
    let clean_id = match validate_release_id(&release_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let reason = match sanitize_release_reason(body.and_then(|Json(req)| req.reason)) {
        Ok(r) => r,
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let template_path = state
        .config
        .root
        .join("releases")
        .join(&clean_id)
        .join("manifest.template.json");

    let _rel_guard = state.releases_lock.lock().await;
    let mut template = match load_release_template(&state.config.root, &clean_id) {
        Ok(t) => t,
        Err(_) => return error_response(StatusCode::NOT_FOUND, "release_not_found"),
    };
    let now = now_ms();
    template.status = ReleaseStatus::Revoked;
    if reason.is_some() {
        template.status_reason = reason.clone();
    }
    template.status_updated_at_ms = Some(now);
    if let Err(error) = atomic_write_json(&template_path, &template) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }

    let revoke_note = match template.status_reason {
        Some(ref r) => format!("release_revoked: {r}"),
        None => "release_revoked".to_string(),
    };

    let mut cancelled_job_ids = Vec::new();
    let mut affected_rollout_ids = Vec::new();
    let mut jobs = state.jobs.lock().await;
    let mut rollouts = state.rollouts.lock().await;

    for job in jobs.values_mut() {
        if job.release_id == clean_id && is_pre_switch_phase(&job.phase) {
            job.phase = "cancelled".into();
            job.message = Some(revoke_note.clone());
            job.updated_at_ms = now;
            record_job_phase_event(
                job,
                now,
                Some(job.bytes_downloaded),
                job.current_version.clone(),
                job.message.clone(),
            );
            if let Err(error) = persist_job(&state.config.root, job) {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
            if let Some(ref rid) = job.rollout_id
                && let Some(rollout) = rollouts.get_mut(rid)
                && let Some(dev_state) = rollout.device_states.get_mut(&job.device_id)
                && dev_state.job_id == job.job_id
            {
                dev_state.phase = "cancelled".into();
                dev_state.message = Some(revoke_note.clone());
                dev_state.updated_at_ms = now;
            }
            cancelled_job_ids.push(job.job_id.clone());
        }
    }

    for rollout in rollouts.values_mut() {
        if rollout.release_id == clean_id {
            let mut changed = false;
            if !rollout.status.is_terminal() {
                rollout.status = RolloutStatus::Aborted;
                rollout.circuit_open_reason = Some(revoke_note.clone());
                rollout.updated_at_ms = now;
                affected_rollout_ids.push(rollout.rollout_id.clone());
                changed = true;
            } else if rollout
                .device_states
                .values()
                .any(|st| st.updated_at_ms == now && st.phase == "cancelled")
            {
                rollout.updated_at_ms = now;
                changed = true;
            }
            if changed && let Err(error) = persist_rollout(&state.config.root, rollout) {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        }
    }

    cancelled_job_ids.sort();
    affected_rollout_ids.sort();
    (
        StatusCode::OK,
        Json(ReleaseLifecycleResponse {
            release: summary_with_object_keys(&template),
            affected_rollout_ids,
            cancelled_job_ids,
        }),
    )
        .into_response()
}

async fn list_devices(State(state): State<AppState>) -> Response {
    let registry = match load_effective_registry(&state.config.root, &state.config.device_registry)
    {
        Ok(reg) => reg,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let mut items: Vec<DeviceEntry> = registry
        .into_iter()
        .map(|(device_id, rec)| DeviceEntry {
            device_id,
            model: rec.model,
            hardware_revision: rec.hardware_revision,
            enabled: rec.enabled,
            ring: rec.ring,
            tags: rec.tags,
        })
        .collect();
    items.sort_by(|a, b| a.device_id.cmp(&b.device_id));
    (StatusCode::OK, Json(items)).into_response()
}

async fn upsert_device(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Json(req): Json<UpsertDeviceRequest>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let model = req.model.trim().to_string();
    let hardware_revision = req.hardware_revision.trim().to_string();
    let ring = req.ring.trim().to_string();
    if model.is_empty() || hardware_revision.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "device_metadata_invalid");
    }
    if !matches!(ring.as_str(), "dev" | "canary" | "prod") {
        return error_response(StatusCode::BAD_REQUEST, "device_ring_invalid");
    }
    let mut seen_tags = BTreeSet::new();
    let mut tags = Vec::new();
    for raw_tag in req.tags {
        let t = raw_tag.trim().to_string();
        if !t.is_empty() && seen_tags.insert(t.clone()) {
            tags.push(t);
        }
    }
    let record = DeviceRecord {
        model: model.clone(),
        hardware_revision: hardware_revision.clone(),
        enabled: req.enabled,
        ring: ring.clone(),
        tags: tags.clone(),
    };

    let _guard = state.devices_lock.lock().await;
    let mut overlay = match load_registry_overlay(&state.config.root) {
        Ok(o) => o,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    overlay.deleted.remove(&clean_id);
    overlay.upserts.insert(clean_id.clone(), record);
    if let Err(error) = persist_registry_overlay(&state.config.root, &overlay) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (
        StatusCode::OK,
        Json(DeviceEntry {
            device_id: clean_id,
            model,
            hardware_revision,
            enabled: req.enabled,
            ring,
            tags,
        }),
    )
        .into_response()
}

async fn delete_device(State(state): State<AppState>, Path(device_id): Path<String>) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let _guard = state.devices_lock.lock().await;
    let existing = match load_effective_registry(&state.config.root, &state.config.device_registry)
    {
        Ok(reg) => reg,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    if !existing.contains_key(&clean_id) {
        return error_response(StatusCode::NOT_FOUND, "device_not_found");
    }
    let mut overlay = match load_registry_overlay(&state.config.root) {
        Ok(o) => o,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    overlay.upserts.remove(&clean_id);
    overlay.deleted.insert(clean_id.clone());
    if let Err(error) = persist_registry_overlay(&state.config.root, &overlay) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({ "deleted": true, "deviceId": clean_id })),
    )
        .into_response()
}

async fn create_bundle_release(
    State(state): State<AppState>,
    Json(req): Json<CreateBundleRequest>,
) -> Response {
    if req.source_release_ids.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "bundle_source_releases_empty");
    }
    let mut bundle_items = Vec::new();
    let mut bundle_object_keys = BTreeMap::new();
    let mut seen_components = BTreeSet::new();
    let mut model = String::new();
    let mut hardware_revision = String::new();
    let mut inherited_min_app_version =
        match normalize_optional_semver(req.min_app_version, "min_app_version_invalid") {
            Ok(v) => v,
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
        };
    let bundle_requires = match normalize_requires_map(&req.requires) {
        Ok(r) => r,
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };

    for raw_id in &req.source_release_ids {
        let src_template = match load_release_template(&state.config.root, raw_id) {
            Ok(tpl) => tpl,
            Err(_) => return error_response(StatusCode::NOT_FOUND, "source_release_not_found"),
        };
        if !src_template.status.is_active() {
            return error_response(StatusCode::CONFLICT, src_template.status.error_code());
        }
        let (comp, item_artifact_type, policy_slot, shadow_frames, activate) = match src_template
            .manifest
            .artifact_type
        {
            ArtifactType::BrainstemRelease => (
                "brainstem".to_string(),
                Some(ArtifactType::BrainstemRelease),
                None,
                None,
                None,
            ),
            ArtifactType::ComponentRelease => {
                match src_template.manifest.component.as_deref().map(str::trim) {
                    Some(c) if !c.is_empty() && c != "ota" => (
                        c.to_string(),
                        Some(ArtifactType::ComponentRelease),
                        None,
                        None,
                        None,
                    ),
                    _ => {
                        return error_response(StatusCode::BAD_REQUEST, "bundle_component_invalid");
                    }
                }
            }
            ArtifactType::PolicyPackage => {
                let Some(slot) = src_template
                    .manifest
                    .policy_slot
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return error_response(StatusCode::BAD_REQUEST, "policy_slot_missing");
                };
                let comp_key = match doso_ota::policy_bundle_component_key(slot) {
                    Ok(k) => k,
                    Err(error) => {
                        return error_response(StatusCode::BAD_REQUEST, &error.to_string());
                    }
                };
                (
                    comp_key,
                    Some(ArtifactType::PolicyPackage),
                    Some(slot.to_string()),
                    src_template.manifest.shadow_frames,
                    src_template.manifest.activate,
                )
            }
            ArtifactType::ReleaseBundle => {
                return error_response(StatusCode::BAD_REQUEST, "bundle_source_type_unsupported");
            }
        };
        if !seen_components.insert(comp.clone()) {
            return error_response(StatusCode::BAD_REQUEST, "bundle_duplicate_component");
        }
        if model.is_empty() {
            model = src_template.manifest.model.clone();
            hardware_revision = src_template.manifest.hardware_revision.clone();
        } else if src_template.manifest.model != model {
            return error_response(StatusCode::CONFLICT, "bundle_source_incompatible");
        } else if doso_ota::is_universal_hardware_revision(&hardware_revision) {
            hardware_revision = src_template.manifest.hardware_revision.clone();
        } else if !doso_ota::hardware_revision_matches(
            &src_template.manifest.hardware_revision,
            &hardware_revision,
        ) {
            return error_response(StatusCode::CONFLICT, "bundle_source_incompatible");
        }
        if src_template.object_key.trim().is_empty() {
            return error_response(StatusCode::BAD_REQUEST, "bundle_object_key_missing");
        }
        if let Some(src_min_app) = src_template.manifest.min_app_version.as_deref()
            && let Ok(clean_src) = doso_ota::validate_semver(src_min_app)
        {
            let should_replace = match inherited_min_app_version.as_deref() {
                None => true,
                Some(cur) => matches!(
                    doso_ota::compare_versions(&clean_src, cur),
                    Ok(std::cmp::Ordering::Greater)
                ),
            };
            if should_replace {
                inherited_min_app_version = Some(clean_src);
            }
        }
        bundle_object_keys.insert(comp.clone(), src_template.object_key.clone());
        bundle_items.push(BundleItem {
            component: comp,
            version: src_template.manifest.version,
            artifact_url: "https://placeholder.invalid/signed-at-dispatch".into(),
            artifact_size_bytes: src_template.manifest.artifact_size_bytes,
            artifact_sha256: src_template.manifest.artifact_sha256,
            artifact_type: item_artifact_type,
            policy_slot,
            shadow_frames,
            activate,
            systemd_unit: src_template.manifest.systemd_unit,
            health_url: src_template.manifest.health_url,
            requires: src_template.manifest.requires,
            delta: None,
        });
    }

    let ordered_items = match order_bundle_items(bundle_items) {
        Ok(items) => items,
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };

    let manifest = Manifest {
        manifest_version: 1,
        release_id: req.release_id,
        channel: req.channel,
        sequence: req.sequence,
        version: req.version,
        issued_at_ms: 0,
        expires_at_ms: (req.manifest_ttl_seconds as i64).saturating_mul(1000),
        model,
        hardware_revision,
        minimum_bootloader_version: req.minimum_bootloader_version,
        minimum_brainstem_version: req.minimum_brainstem_version,
        minimum_battery_percent: req.minimum_battery_percent,
        min_app_version: inherited_min_app_version,
        artifact_url: String::new(),
        artifact_size_bytes: 0,
        artifact_sha256: String::new(),
        key_id: state.config.signing_key_id.clone(),
        rollback_policy: RollbackPolicy {
            mode: "automatic".into(),
            health_timeout_ms: req.health_timeout_ms,
        },
        artifact_type: ArtifactType::ReleaseBundle,
        policy_slot: None,
        shadow_frames: None,
        activate: None,
        component: None,
        systemd_unit: None,
        health_url: None,
        requires: bundle_requires,
        bundle_items: ordered_items,
        delta: None,
    };

    let template = ReleaseTemplate {
        manifest,
        object_key: String::new(),
        bundle_object_keys,
        delta_object_key: None,
        changelog: req.changelog,
        published_at_ms: Some(now_ms()),
        status: ReleaseStatus::Active,
        status_reason: None,
        status_updated_at_ms: None,
    };
    register_release(State(state), Json(template)).await
}

async fn list_all_releases(State(state): State<AppState>) -> Response {
    match load_all_releases(&state.config.root) {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

async fn releases(State(state): State<AppState>, Path(device_id): Path<String>) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let device =
        match lookup_enabled_device(&state.config.root, &state.config.device_registry, &clean_id) {
            Ok(Some(device)) => device,
            Ok(None) => return error_response(StatusCode::NOT_FOUND, "device_not_found"),
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        };
    match load_releases(&state.config.root, &device) {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

async fn start_job(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Json(request): Json<StartRequest>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let device =
        match lookup_enabled_device(&state.config.root, &state.config.device_registry, &clean_id) {
            Ok(Some(device)) => device,
            Ok(None) => return error_response(StatusCode::NOT_FOUND, "device_not_found"),
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        };
    if let Err(error) = ensure_request(&request) {
        return error_response(StatusCode::BAD_REQUEST, &error.to_string());
    }
    let release_id = request.release_id.trim().to_string();
    let idempotency_key = request.idempotency_key.trim().to_string();
    let mut jobs = state.jobs.lock().await;
    if let Some(job) = jobs
        .values()
        .find(|job| job.device_id == clean_id && job.idempotency_key == idempotency_key)
    {
        if job.release_id != release_id {
            return error_response(StatusCode::CONFLICT, "idempotency_key_conflict");
        }
        return (StatusCode::ACCEPTED, Json(job)).into_response();
    }
    if jobs
        .values()
        .any(|job| job.device_id == clean_id && is_active_phase(&job.phase))
    {
        return error_response(StatusCode::CONFLICT, "job_already_active");
    }
    let template = match load_release_template(&state.config.root, &release_id) {
        Ok(template) => template,
        Err(error) => return error_response(StatusCode::NOT_FOUND, &error.to_string()),
    };
    if !template.status.is_active() {
        return error_response(StatusCode::CONFLICT, template.status.error_code());
    }
    if template.manifest.model != device.model
        || !doso_ota::hardware_revision_matches(
            &template.manifest.hardware_revision,
            &device.hardware_revision,
        )
    {
        return error_response(StatusCode::CONFLICT, "release_incompatible");
    }
    let now = now_ms();
    let envelope = match build_signed_envelope(
        &state.config,
        &state.signing_key,
        template,
        now,
        Some(&device.hardware_revision),
    ) {
        Ok(envelope) => envelope,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let mut job = Job {
        job_id: Uuid::new_v4().to_string(),
        device_id: clean_id,
        release_id,
        idempotency_key,
        phase: "scheduled".into(),
        manifest: envelope,
        created_at_ms: now,
        updated_at_ms: now,
        bytes_downloaded: 0,
        current_version: None,
        message: None,
        rollout_id: None,
        phase_history: Vec::new(),
    };
    record_job_phase_event(&mut job, now, Some(0), None, None);
    if let Err(error) = persist_job(&state.config.root, &job) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    jobs.insert(job.job_id.clone(), job.clone());
    (StatusCode::ACCEPTED, Json(job)).into_response()
}

async fn list_jobs(State(state): State<AppState>, Query(query): Query<ListJobsQuery>) -> Response {
    let filter_device = match query
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_device_id(raw) {
            Ok(id) => Some(id.to_string()),
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
        },
        None => None,
    };
    let limit = query.limit.unwrap_or(150).clamp(1, 500);
    let jobs = state.jobs.lock().await;
    let mut items: Vec<JobSummary> = jobs
        .values()
        .filter(|job| {
            filter_device
                .as_deref()
                .is_none_or(|dev| job.device_id == dev)
        })
        .map(JobSummary::from)
        .collect();
    items.sort_by(|a, b| {
        b.updated_at_ms
            .max(b.created_at_ms)
            .cmp(&a.updated_at_ms.max(a.created_at_ms))
            .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
    });
    items.truncate(limit);
    (StatusCode::OK, Json(items)).into_response()
}

async fn list_device_jobs(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Query(query): Query<ListJobsQuery>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let jobs = state.jobs.lock().await;
    let mut items: Vec<JobSummary> = jobs
        .values()
        .filter(|job| job.device_id == clean_id)
        .map(JobSummary::from)
        .collect();
    items.sort_by(|a, b| {
        b.updated_at_ms
            .max(b.created_at_ms)
            .cmp(&a.updated_at_ms.max(a.created_at_ms))
            .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
    });
    items.truncate(limit);
    (StatusCode::OK, Json(items)).into_response()
}

async fn read_job(
    State(state): State<AppState>,
    Path((device_id, job_id)): Path<(String, String)>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let jobs = state.jobs.lock().await;
    match jobs.get(&job_id).filter(|job| job.device_id == clean_id) {
        Some(job) => (StatusCode::OK, Json(job)).into_response(),
        None => error_response(StatusCode::NOT_FOUND, "job_not_found"),
    }
}

async fn cancel_job(
    State(state): State<AppState>,
    Path((device_id, job_id)): Path<(String, String)>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let mut jobs = state.jobs.lock().await;
    let Some(job) = jobs
        .get_mut(&job_id)
        .filter(|job| job.device_id == clean_id)
    else {
        return error_response(StatusCode::NOT_FOUND, "job_not_found");
    };
    if job.phase == "cancelled" {
        return (StatusCode::OK, Json(job)).into_response();
    }
    if !is_pre_switch_phase(&job.phase) {
        return error_response(StatusCode::CONFLICT, "job_not_cancellable");
    }
    let now = now_ms();
    job.phase = "cancelled".into();
    job.updated_at_ms = now;
    record_job_phase_event(
        job,
        now,
        Some(job.bytes_downloaded),
        job.current_version.clone(),
        job.message.clone(),
    );
    if let Err(error) = persist_job(&state.config.root, job) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    let cancelled_job = job.clone();
    if let Some(ref rid) = cancelled_job.rollout_id {
        let mut rollouts = state.rollouts.lock().await;
        if let Some(rollout) = rollouts.get_mut(rid) {
            if let Some(dev_state) = rollout.device_states.get_mut(&clean_id)
                && dev_state.job_id == cancelled_job.job_id
            {
                dev_state.phase = "cancelled".into();
                dev_state.updated_at_ms = now;
            }
            rollout.updated_at_ms = now;
            if let Err(error) = persist_rollout(&state.config.root, rollout) {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        }
    }
    (StatusCode::OK, Json(cancelled_job)).into_response()
}

async fn agent_read_job(
    State(state): State<AppState>,
    Path((device_id, job_id)): Path<(String, String)>,
    Query(query): Query<AgentReadJobQuery>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let registry = match load_effective_registry(&state.config.root, &state.config.device_registry)
    {
        Ok(reg) => reg,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let Some(device) = registry.get(&clean_id).filter(|d| d.enabled).cloned() else {
        return error_response(StatusCode::NOT_FOUND, "device_not_found");
    };

    let want_refresh = parse_truthy_flag(query.refresh.as_deref());
    let mut jobs = state.jobs.lock().await;
    let mut rollouts = state.rollouts.lock().await;
    let Some(job) = jobs
        .get_mut(&job_id)
        .filter(|job| job.device_id == clean_id)
    else {
        return error_response(StatusCode::NOT_FOUND, "job_not_found");
    };

    let now = now_ms();
    if is_pre_switch_phase(&job.phase) {
        let mut cancel_reason: Option<String> = None;
        let mut allow_refresh = true;

        match load_release_template(&state.config.root, &job.release_id) {
            Ok(tpl) => match tpl.status {
                ReleaseStatus::Active => {}
                ReleaseStatus::Paused => allow_refresh = false,
                ReleaseStatus::Revoked => {
                    cancel_reason = Some(match tpl.status_reason {
                        Some(ref r) => format!("release_revoked: {r}"),
                        None => "release_revoked".to_string(),
                    });
                }
            },
            Err(_) => {
                allow_refresh = false;
            }
        }

        if cancel_reason.is_none()
            && let Some(ref rid) = job.rollout_id
            && let Some(rollout) = rollouts.get(rid)
        {
            match rollout.status {
                RolloutStatus::Active => {}
                RolloutStatus::Aborted => {
                    cancel_reason = Some("rollout_aborted".to_string());
                }
                _ => {
                    allow_refresh = false;
                }
            }
        }

        if let Some(reason) = cancel_reason {
            job.phase = "cancelled".into();
            job.message = Some(reason.clone());
            job.updated_at_ms = now;
            record_job_phase_event(
                job,
                now,
                Some(job.bytes_downloaded),
                job.current_version.clone(),
                job.message.clone(),
            );
            if let Err(error) = persist_job(&state.config.root, job) {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
            if let Some(ref rid) = job.rollout_id
                && let Some(rollout) = rollouts.get_mut(rid)
            {
                if let Some(dev_state) = rollout.device_states.get_mut(&clean_id)
                    && dev_state.job_id == job.job_id
                {
                    dev_state.phase = "cancelled".into();
                    dev_state.message = Some(reason);
                    dev_state.updated_at_ms = now;
                }
                rollout.updated_at_ms = now;
                let _ = persist_rollout(&state.config.root, rollout);
            }
        } else if want_refresh && allow_refresh {
            let template = match load_release_template(&state.config.root, &job.release_id) {
                Ok(template) => template,
                Err(error) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
                }
            };
            let envelope = match build_signed_envelope(
                &state.config,
                &state.signing_key,
                template,
                now,
                Some(&device.hardware_revision),
            ) {
                Ok(envelope) => envelope,
                Err(error) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
                }
            };
            job.manifest = envelope.clone();
            job.updated_at_ms = now;
            if let Err(error) = persist_job(&state.config.root, job) {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
            return (
                StatusCode::OK,
                Json(AgentJobStatusResponse {
                    job_id: job.job_id.clone(),
                    device_id: job.device_id.clone(),
                    phase: job.phase.clone(),
                    terminal: false,
                    manifest: Some(envelope),
                }),
            )
                .into_response();
        }
    }

    let terminal = is_terminal_phase(&job.phase);
    (
        StatusCode::OK,
        Json(AgentJobStatusResponse {
            job_id: job.job_id.clone(),
            device_id: job.device_id.clone(),
            phase: job.phase.clone(),
            terminal,
            manifest: None,
        }),
    )
        .into_response()
}

async fn agent_next_job(State(state): State<AppState>, Path(device_id): Path<String>) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let registry = match load_effective_registry(&state.config.root, &state.config.device_registry)
    {
        Ok(reg) => reg,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let Some(device) = registry.get(&clean_id).filter(|d| d.enabled).cloned() else {
        return error_response(StatusCode::NOT_FOUND, "device_not_found");
    };

    let mut jobs = state.jobs.lock().await;
    let mut rollouts = state.rollouts.lock().await;
    let now = now_ms();

    let mut candidate_ids: Vec<(i64, String)> = jobs
        .values()
        .filter(|job| {
            job.device_id == clean_id
                && matches!(job.phase.as_str(), "scheduled" | "downloading")
                && (state.config.rollout_auto_dispatch || job.rollout_id.is_none())
        })
        .map(|job| (job.created_at_ms, job.job_id.clone()))
        .collect();
    candidate_ids.sort();

    for (_, next_id) in candidate_ids {
        let Some(job) = jobs.get_mut(&next_id) else {
            continue;
        };
        let template = match load_release_template(&state.config.root, &job.release_id) {
            Ok(template) => template,
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        };
        if template.status == ReleaseStatus::Revoked {
            let reason = match template.status_reason {
                Some(ref r) => format!("release_revoked: {r}"),
                None => "release_revoked".to_string(),
            };
            job.phase = "cancelled".into();
            job.message = Some(reason.clone());
            job.updated_at_ms = now;
            record_job_phase_event(
                job,
                now,
                Some(job.bytes_downloaded),
                job.current_version.clone(),
                job.message.clone(),
            );
            let _ = persist_job(&state.config.root, job);
            if let Some(ref rid) = job.rollout_id
                && let Some(rollout) = rollouts.get_mut(rid)
                && let Some(dev_state) = rollout.device_states.get_mut(&clean_id)
                && dev_state.job_id == job.job_id
            {
                dev_state.phase = "cancelled".into();
                dev_state.message = Some(reason);
                dev_state.updated_at_ms = now;
                rollout.updated_at_ms = now;
                let _ = persist_rollout(&state.config.root, rollout);
            }
            continue;
        }
        if template.status == ReleaseStatus::Paused {
            continue;
        }
        if let Some(ref rid) = job.rollout_id
            && let Some(rollout) = rollouts.get_mut(rid)
        {
            if rollout.status == RolloutStatus::Aborted {
                job.phase = "cancelled".into();
                job.message = Some("rollout_aborted".into());
                job.updated_at_ms = now;
                record_job_phase_event(
                    job,
                    now,
                    Some(job.bytes_downloaded),
                    job.current_version.clone(),
                    job.message.clone(),
                );
                let _ = persist_job(&state.config.root, job);
                if let Some(dev_state) = rollout.device_states.get_mut(&clean_id)
                    && dev_state.job_id == job.job_id
                {
                    dev_state.phase = "cancelled".into();
                    dev_state.message = Some("rollout_aborted".into());
                    dev_state.updated_at_ms = now;
                    rollout.updated_at_ms = now;
                    let _ = persist_rollout(&state.config.root, rollout);
                }
                continue;
            }
            if rollout.status != RolloutStatus::Active {
                continue;
            }
        }
        match build_signed_envelope(
            &state.config,
            &state.signing_key,
            template,
            now,
            Some(&device.hardware_revision),
        ) {
            Ok(envelope) => {
                job.manifest = envelope;
                job.updated_at_ms = now;
                if let Err(error) = persist_job(&state.config.root, job) {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
                }
            }
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        }
        return (StatusCode::OK, Json(job.clone())).into_response();
    }

    // Server-side kill-switch: never auto-dispatch rollout jobs unless explicitly enabled.
    if !state.config.rollout_auto_dispatch {
        return StatusCode::NO_CONTENT.into_response();
    }

    // Do not auto-assign a rollout job if the device already has another active job in flight.
    if jobs
        .values()
        .any(|job| job.device_id == clean_id && is_active_phase(&job.phase))
    {
        return StatusCode::NO_CONTENT.into_response();
    }

    // Evaluate active canary rollouts in deterministic creation order.
    let mut rollout_ids: Vec<(i64, String)> = rollouts
        .values()
        .map(|r| (r.created_at_ms, r.rollout_id.clone()))
        .collect();
    rollout_ids.sort();

    for (_, rid) in rollout_ids {
        let Some(rollout) = rollouts.get_mut(&rid) else {
            continue;
        };
        if maybe_auto_promote(rollout, &registry, now)
            && let Err(error) = persist_rollout(&state.config.root, rollout)
        {
            eprintln!("persist_rollout_auto_promote_failed rollout_id={rid} err={error}");
        }
        let Some(stage_idx) = eligible_stage_for_device(rollout, &clean_id, &device) else {
            continue;
        };
        let template = match load_release_template(&state.config.root, &rollout.release_id) {
            Ok(t) => t,
            Err(_) => continue,
        };
        if !template.status.is_active() {
            continue;
        }
        if template.manifest.model != device.model
            || !doso_ota::hardware_revision_matches(
                &template.manifest.hardware_revision,
                &device.hardware_revision,
            )
        {
            continue;
        }
        let envelope = match build_signed_envelope(
            &state.config,
            &state.signing_key,
            template,
            now,
            Some(&device.hardware_revision),
        ) {
            Ok(env) => env,
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        };
        let mut job = Job {
            job_id: Uuid::new_v4().to_string(),
            device_id: clean_id.clone(),
            release_id: rollout.release_id.clone(),
            idempotency_key: format!("rollout:{rid}:{clean_id}:{stage_idx}"),
            phase: "scheduled".into(),
            manifest: envelope,
            created_at_ms: now,
            updated_at_ms: now,
            bytes_downloaded: 0,
            current_version: None,
            message: None,
            rollout_id: Some(rid.clone()),
            phase_history: Vec::new(),
        };
        record_job_phase_event(&mut job, now, Some(0), None, None);
        if let Err(error) = persist_job(&state.config.root, &job) {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
        }
        rollout.device_states.insert(
            clean_id.clone(),
            RolloutDeviceState {
                device_id: clean_id.clone(),
                stage_index: stage_idx,
                job_id: job.job_id.clone(),
                phase: job.phase.clone(),
                assigned_at_ms: now,
                updated_at_ms: now,
                message: None,
            },
        );
        rollout.updated_at_ms = now;
        if let Err(error) = persist_rollout(&state.config.root, rollout) {
            rollout.device_states.remove(&clean_id);
            let _ = fs::remove_file(
                state
                    .config
                    .root
                    .join("jobs")
                    .join(format!("{}.json", job.job_id)),
            );
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
        }
        jobs.insert(job.job_id.clone(), job.clone());
        return (StatusCode::OK, Json(job)).into_response();
    }

    StatusCode::NO_CONTENT.into_response()
}

async fn agent_report_job(
    State(state): State<AppState>,
    Path((device_id, job_id)): Path<(String, String)>,
    Json(report): Json<AgentReportRequest>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let registry = match load_effective_registry(&state.config.root, &state.config.device_registry)
    {
        Ok(reg) => reg,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    if !registry.get(&clean_id).is_some_and(|d| d.enabled) {
        return error_response(StatusCode::NOT_FOUND, "device_not_found");
    }
    if !is_valid_agent_phase(&report.phase) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_phase");
    }
    let mut jobs = state.jobs.lock().await;
    let Some(job) = jobs
        .get_mut(&job_id)
        .filter(|job| job.device_id == clean_id)
    else {
        return error_response(StatusCode::NOT_FOUND, "job_not_found");
    };
    if is_terminal_phase(&job.phase) && job.phase != report.phase {
        let cloud_phase = job.phase.clone();
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": {
                    "code": "job_already_terminal",
                    "message": format!("job is already in terminal phase '{cloud_phase}'"),
                    "cloudPhase": cloud_phase
                }
            })),
        )
            .into_response();
    }
    let now = now_ms();
    let phase_changed = job.phase != report.phase;
    let is_error_phase = matches!(
        report.phase.as_str(),
        "failed" | "rolled_back" | "recovery_required" | "rollback_pending" | "rolling_back"
    );
    job.phase = report.phase;
    if let Some(bytes) = report.bytes_downloaded {
        job.bytes_downloaded = bytes;
    }
    if let Some(version) = report.current_version {
        job.current_version = Some(version);
    }
    if let Some(message) = report.message {
        let scrubbed = redact_and_truncate_text(&message, MAX_JOB_MESSAGE_BYTES);
        job.message = (!scrubbed.is_empty()).then_some(scrubbed);
    } else if phase_changed && !is_error_phase {
        // Clear stale error/waiting_safe_window messages once the job advances cleanly.
        job.message = None;
    }
    job.updated_at_ms = now;
    record_job_phase_event(
        job,
        now,
        Some(job.bytes_downloaded),
        job.current_version.clone(),
        job.message.clone(),
    );
    if let Err(error) = persist_job(&state.config.root, job) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    let updated_job = job.clone();

    if let Some(ref rid) = updated_job.rollout_id {
        let mut rollouts = state.rollouts.lock().await;
        if let Some(rollout) = rollouts.get_mut(rid) {
            if let Some(dev_state) = rollout.device_states.get_mut(&clean_id) {
                dev_state.phase = updated_job.phase.clone();
                dev_state.updated_at_ms = now;
                dev_state.message = updated_job.message.clone();
            }
            rollout.updated_at_ms = now;
            if !evaluate_circuit_breaker(rollout, &clean_id, &updated_job.phase, now) {
                maybe_auto_promote(rollout, &registry, now);
            }
            if let Err(error) = persist_rollout(&state.config.root, rollout) {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
        }
    }

    (StatusCode::OK, Json(updated_job)).into_response()
}

async fn create_rollout(
    State(state): State<AppState>,
    Json(req): Json<CreateRolloutRequest>,
) -> Response {
    if let Err(error) = validate_rollout_request(&req) {
        return error_response(StatusCode::BAD_REQUEST, &error.to_string());
    }
    let release_id = req.release_id.trim().to_string();
    let template = match load_release_template(&state.config.root, &release_id) {
        Ok(t) => t,
        Err(error) => return error_response(StatusCode::NOT_FOUND, &error.to_string()),
    };
    if !template.status.is_active() {
        return error_response(StatusCode::CONFLICT, template.status.error_code());
    }
    for stage in &req.stages {
        if !channel_allows_ring(&template.manifest.channel, &stage.ring) {
            return error_response(StatusCode::CONFLICT, "rollout_channel_ring_mismatch");
        }
    }
    if template.manifest.artifact_type == ArtifactType::ReleaseBundle {
        if template.manifest.bundle_items.is_empty() {
            return error_response(StatusCode::CONFLICT, "bundle_items_empty");
        }
    } else if template.object_key.trim().is_empty() {
        return error_response(StatusCode::CONFLICT, "release_object_key_missing");
    }
    let target_model = req
        .target_model
        .clone()
        .unwrap_or_else(|| template.manifest.model.clone());
    if target_model != template.manifest.model {
        return error_response(StatusCode::CONFLICT, "rollout_model_mismatch");
    }
    let target_hardware_revision = req.target_hardware_revision.clone().or_else(|| {
        if doso_ota::is_universal_hardware_revision(&template.manifest.hardware_revision) {
            None
        } else {
            Some(template.manifest.hardware_revision.clone())
        }
    });
    if let Some(ref hw) = target_hardware_revision
        && !doso_ota::hardware_revision_matches(&template.manifest.hardware_revision, hw)
    {
        return error_response(StatusCode::CONFLICT, "rollout_hardware_mismatch");
    }

    let mut seen_devices = BTreeSet::new();
    let mut target_device_ids = Vec::new();
    for raw_dev in req.target_device_ids {
        let clean_dev = raw_dev.trim().to_string();
        if !clean_dev.is_empty() && seen_devices.insert(clean_dev.clone()) {
            target_device_ids.push(clean_dev);
        }
    }

    let rollout_id = match req.rollout_id {
        Some(id) => id.trim().to_owned(),
        None => format!("ro-{}", Uuid::new_v4()),
    };
    let now = now_ms();
    let mut rollouts = state.rollouts.lock().await;
    if rollouts.contains_key(&rollout_id) {
        return error_response(StatusCode::CONFLICT, "rollout_already_exists");
    }
    let campaign = RolloutCampaign {
        rollout_id: rollout_id.clone(),
        release_id,
        target_model,
        target_hardware_revision,
        target_tags: req.target_tags,
        target_device_ids,
        stages: req.stages,
        circuit_breaker: req.circuit_breaker,
        status: if state.config.rollout_auto_dispatch {
            RolloutStatus::Active
        } else {
            RolloutStatus::PausedManual
        },
        current_stage_index: 0,
        created_at_ms: now,
        updated_at_ms: now,
        stage_started_at_ms: now,
        circuit_open_reason: None,
        device_states: BTreeMap::new(),
    };
    if let Err(error) = persist_rollout(&state.config.root, &campaign) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    let view = build_rollout_view(&campaign);
    rollouts.insert(rollout_id, campaign);
    (StatusCode::CREATED, Json(view)).into_response()
}

async fn list_rollouts(State(state): State<AppState>) -> Response {
    let registry = match load_effective_registry(&state.config.root, &state.config.device_registry)
    {
        Ok(reg) => reg,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let now = now_ms();
    let mut rollouts = state.rollouts.lock().await;
    let mut views = Vec::with_capacity(rollouts.len());
    for campaign in rollouts.values_mut() {
        if maybe_auto_promote(campaign, &registry, now)
            && let Err(error) = persist_rollout(&state.config.root, campaign)
        {
            eprintln!(
                "persist_rollout_auto_promote_failed rollout_id={} err={error}",
                campaign.rollout_id
            );
        }
        views.push(build_rollout_view(campaign));
    }
    views.sort_by_key(|v| (v.campaign.created_at_ms, v.campaign.rollout_id.clone()));
    let mut resp = (StatusCode::OK, Json(views)).into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-rollout-auto-dispatch"),
        header::HeaderValue::from_static(if state.config.rollout_auto_dispatch {
            "true"
        } else {
            "false"
        }),
    );
    resp
}

async fn get_rollout(State(state): State<AppState>, Path(rollout_id): Path<String>) -> Response {
    let clean_id = match validate_rollout_id(&rollout_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let registry = match load_effective_registry(&state.config.root, &state.config.device_registry)
    {
        Ok(reg) => reg,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    let now = now_ms();
    let mut rollouts = state.rollouts.lock().await;
    let Some(campaign) = rollouts.get_mut(&clean_id) else {
        return error_response(StatusCode::NOT_FOUND, "rollout_not_found");
    };
    if maybe_auto_promote(campaign, &registry, now)
        && let Err(error) = persist_rollout(&state.config.root, campaign)
    {
        eprintln!("persist_rollout_auto_promote_failed rollout_id={clean_id} err={error}");
    }
    (StatusCode::OK, Json(build_rollout_view(campaign))).into_response()
}

async fn promote_rollout(
    State(state): State<AppState>,
    Path(rollout_id): Path<String>,
) -> Response {
    let clean_id = match validate_rollout_id(&rollout_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let mut rollouts = state.rollouts.lock().await;
    let Some(campaign) = rollouts.get_mut(&clean_id) else {
        return error_response(StatusCode::NOT_FOUND, "rollout_not_found");
    };
    if campaign.status != RolloutStatus::Active {
        return error_response(StatusCode::CONFLICT, "rollout_not_active");
    }
    if let Ok(tpl) = load_release_template(&state.config.root, &campaign.release_id)
        && !tpl.status.is_active()
    {
        return error_response(StatusCode::CONFLICT, tpl.status.error_code());
    }
    let now = now_ms();
    if campaign.current_stage_index + 1 < campaign.stages.len() {
        campaign.current_stage_index += 1;
        campaign.stage_started_at_ms = now;
    } else {
        campaign.status = RolloutStatus::Completed;
    }
    campaign.updated_at_ms = now;
    if let Err(error) = persist_rollout(&state.config.root, campaign) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (StatusCode::OK, Json(build_rollout_view(campaign))).into_response()
}

async fn pause_rollout(State(state): State<AppState>, Path(rollout_id): Path<String>) -> Response {
    let clean_id = match validate_rollout_id(&rollout_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let mut rollouts = state.rollouts.lock().await;
    let Some(campaign) = rollouts.get_mut(&clean_id) else {
        return error_response(StatusCode::NOT_FOUND, "rollout_not_found");
    };
    if campaign.status != RolloutStatus::Active {
        return error_response(StatusCode::CONFLICT, "rollout_not_active");
    }
    campaign.status = RolloutStatus::PausedManual;
    campaign.updated_at_ms = now_ms();
    if let Err(error) = persist_rollout(&state.config.root, campaign) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (StatusCode::OK, Json(build_rollout_view(campaign))).into_response()
}

async fn resume_rollout(State(state): State<AppState>, Path(rollout_id): Path<String>) -> Response {
    let clean_id = match validate_rollout_id(&rollout_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let mut rollouts = state.rollouts.lock().await;
    let Some(campaign) = rollouts.get_mut(&clean_id) else {
        return error_response(StatusCode::NOT_FOUND, "rollout_not_found");
    };
    if !matches!(
        campaign.status,
        RolloutStatus::PausedManual | RolloutStatus::PausedCircuitOpen
    ) {
        return error_response(StatusCode::CONFLICT, "rollout_not_paused");
    }
    if let Ok(tpl) = load_release_template(&state.config.root, &campaign.release_id)
        && !tpl.status.is_active()
    {
        return error_response(StatusCode::CONFLICT, tpl.status.error_code());
    }
    let now = now_ms();
    campaign.status = RolloutStatus::Active;
    campaign.circuit_open_reason = None;
    campaign.stage_started_at_ms = now;
    campaign.updated_at_ms = now;
    if let Err(error) = persist_rollout(&state.config.root, campaign) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (StatusCode::OK, Json(build_rollout_view(campaign))).into_response()
}

async fn abort_rollout(State(state): State<AppState>, Path(rollout_id): Path<String>) -> Response {
    let clean_id = match validate_rollout_id(&rollout_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let mut jobs = state.jobs.lock().await;
    let mut rollouts = state.rollouts.lock().await;
    let Some(campaign) = rollouts.get_mut(&clean_id) else {
        return error_response(StatusCode::NOT_FOUND, "rollout_not_found");
    };
    if campaign.status.is_terminal() {
        return error_response(StatusCode::CONFLICT, "rollout_already_terminal");
    }
    let now = now_ms();
    campaign.status = RolloutStatus::Aborted;
    campaign.updated_at_ms = now;
    for job in jobs.values_mut() {
        if job.rollout_id.as_deref() == Some(clean_id.as_str()) && is_pre_switch_phase(&job.phase) {
            job.phase = "cancelled".into();
            job.message = Some("rollout_aborted".into());
            job.updated_at_ms = now;
            record_job_phase_event(
                job,
                now,
                Some(job.bytes_downloaded),
                job.current_version.clone(),
                job.message.clone(),
            );
            if let Err(error) = persist_job(&state.config.root, job) {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
            if let Some(dev_state) = campaign.device_states.get_mut(&job.device_id)
                && dev_state.job_id == job.job_id
            {
                dev_state.phase = "cancelled".into();
                dev_state.message = Some("rollout_aborted".into());
                dev_state.updated_at_ms = now;
            }
        }
    }
    if let Err(error) = persist_rollout(&state.config.root, campaign) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (StatusCode::OK, Json(build_rollout_view(campaign))).into_response()
}

async fn create_device_command(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Json(req): Json<CreateCommandRequest>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    match lookup_enabled_device(&state.config.root, &state.config.device_registry, &clean_id) {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::FORBIDDEN, "device_not_authorized"),
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
    let now = now_ms();
    let cmd = match command::build_command(&clean_id, req, now) {
        Ok(c) => c,
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let mut commands = state.commands.lock().await;
    command::expire_stale_commands(&state.config.root, &mut commands, now);
    if let Err(error) = command::persist_command(&state.config.root, &cmd) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    commands.insert(cmd.command_id.clone(), cmd.clone());
    (StatusCode::ACCEPTED, Json(cmd)).into_response()
}

async fn list_device_commands(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let now = now_ms();
    let mut commands = state.commands.lock().await;
    command::expire_stale_commands(&state.config.root, &mut commands, now);
    let mut list: Vec<RemoteCommand> = commands
        .values()
        .filter(|c| c.device_id == clean_id)
        .cloned()
        .collect();
    list.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.command_id.cmp(&a.command_id))
    });
    list.truncate(30);
    (StatusCode::OK, Json(list)).into_response()
}

async fn cancel_device_command(
    State(state): State<AppState>,
    Path((device_id, command_id)): Path<(String, String)>,
) -> Response {
    let clean_dev = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let clean_cmd = match command::validate_command_id(&command_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let mut commands = state.commands.lock().await;
    let Some(cmd) = commands.get_mut(&clean_cmd) else {
        return error_response(StatusCode::NOT_FOUND, "command_not_found");
    };
    if cmd.device_id != clean_dev {
        return error_response(StatusCode::NOT_FOUND, "command_not_found");
    }
    if cmd.status.is_terminal() {
        return error_response(StatusCode::CONFLICT, "command_already_terminal");
    }
    cmd.status = RemoteCommandStatus::Cancelled;
    cmd.updated_at_ms = now_ms();
    let updated = cmd.clone();
    if let Err(error) = command::persist_command(&state.config.root, &updated) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (StatusCode::OK, Json(updated)).into_response()
}

async fn agent_next_command(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
) -> Response {
    let clean_id = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    match lookup_enabled_device(&state.config.root, &state.config.device_registry, &clean_id) {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::FORBIDDEN, "device_not_authorized"),
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
    let now = now_ms();
    let mut commands = state.commands.lock().await;
    command::expire_stale_commands(&state.config.root, &mut commands, now);
    let next_id = commands
        .values()
        .filter(|c| c.device_id == clean_id && c.status.is_deliverable())
        .min_by_key(|c| (c.created_at_ms, c.command_id.clone()))
        .map(|c| c.command_id.clone());
    let Some(cmd_id) = next_id else {
        return StatusCode::NO_CONTENT.into_response();
    };
    let Some(cmd) = commands.get_mut(&cmd_id) else {
        return StatusCode::NO_CONTENT.into_response();
    };
    if cmd.status == RemoteCommandStatus::Pending {
        cmd.status = RemoteCommandStatus::Dispatched;
        cmd.updated_at_ms = now;
        let _ = command::persist_command(&state.config.root, cmd);
    }
    (StatusCode::OK, Json(cmd.clone())).into_response()
}

async fn agent_report_command(
    State(state): State<AppState>,
    Path((device_id, command_id)): Path<(String, String)>,
    Json(req): Json<AgentCommandReportRequest>,
) -> Response {
    let clean_dev = match validate_device_id(&device_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let clean_cmd = match command::validate_command_id(&command_id) {
        Ok(id) => id.to_string(),
        Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    if !matches!(
        req.status,
        RemoteCommandStatus::Running | RemoteCommandStatus::Succeeded | RemoteCommandStatus::Failed
    ) {
        return error_response(StatusCode::BAD_REQUEST, "command_status_invalid");
    }
    let mut commands = state.commands.lock().await;
    let Some(cmd) = commands.get_mut(&clean_cmd) else {
        return error_response(StatusCode::NOT_FOUND, "command_not_found");
    };
    if cmd.device_id != clean_dev {
        return error_response(StatusCode::NOT_FOUND, "command_not_found");
    }
    if cmd.status.is_terminal() {
        return (StatusCode::OK, Json(cmd.clone())).into_response();
    }
    cmd.status = req.status;
    cmd.updated_at_ms = now_ms();
    if let Some(out) = req.output {
        cmd.output = Some(command::truncate_utf8(
            &out,
            command::MAX_COMMAND_OUTPUT_BYTES,
        ));
    }
    if let Some(err) = req.error {
        cmd.error = Some(command::truncate_utf8(
            &err,
            command::MAX_COMMAND_ERROR_BYTES,
        ));
    }
    let updated = cmd.clone();
    if let Err(error) = command::persist_command(&state.config.root, &updated) {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
    }
    (StatusCode::OK, Json(updated)).into_response()
}

fn is_pre_switch_phase(phase: &str) -> bool {
    matches!(
        phase,
        "scheduled" | "downloading" | "verifying" | "waiting_safe_window"
    )
}

fn is_active_phase(phase: &str) -> bool {
    matches!(
        phase,
        "scheduled"
            | "downloading"
            | "verifying"
            | "waiting_safe_window"
            | "installing"
            | "rebooting"
            | "health_checking"
            | "rollback_pending"
            | "rolling_back"
    )
}

fn is_terminal_phase(phase: &str) -> bool {
    matches!(
        phase,
        "succeeded" | "rolled_back" | "failed" | "cancelled" | "recovery_required"
    )
}

fn is_valid_agent_phase(phase: &str) -> bool {
    matches!(
        phase,
        "downloading"
            | "verifying"
            | "waiting_safe_window"
            | "installing"
            | "rebooting"
            | "health_checking"
            | "succeeded"
            | "rollback_pending"
            | "rolling_back"
            | "rolled_back"
            | "recovery_required"
            | "failed"
            | "cancelled"
    )
}

fn registry_overlay_path(root: &FsPath) -> PathBuf {
    root.join("devices.override.json")
}

fn load_registry_overlay(root: &FsPath) -> Result<DeviceRegistryOverlay> {
    let path = registry_overlay_path(root);
    if !path.is_file() {
        return Ok(DeviceRegistryOverlay::default());
    }
    let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
}

fn persist_registry_overlay(root: &FsPath, overlay: &DeviceRegistryOverlay) -> Result<()> {
    atomic_write_json(&registry_overlay_path(root), overlay)
}

fn load_registry(path: &FsPath) -> Result<HashMap<String, DeviceRecord>> {
    let bytes =
        fs::read(path).with_context(|| format!("read device registry {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("parse device registry {}", path.display()))
}

fn load_effective_registry(
    root: &FsPath,
    static_path: &FsPath,
) -> Result<HashMap<String, DeviceRecord>> {
    let mut registry = load_registry(static_path)?;
    let overlay = load_registry_overlay(root)?;
    for deleted_id in overlay.deleted {
        registry.remove(&deleted_id);
    }
    for (id, rec) in overlay.upserts {
        registry.insert(id, rec);
    }
    Ok(registry)
}

fn lookup_enabled_device(
    root: &FsPath,
    static_path: &FsPath,
    device_id: &str,
) -> Result<Option<DeviceRecord>> {
    let registry = load_effective_registry(root, static_path)?;
    Ok(registry.get(device_id).filter(|d| d.enabled).cloned())
}

fn validate_release_id(release_id: &str) -> Result<&str> {
    let id = release_id.trim();
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && !id.starts_with('.')
            && !id.contains("..")
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "release_id_invalid"
    );
    Ok(id)
}

fn load_release_template(root: &FsPath, release_id: &str) -> Result<ReleaseTemplate> {
    let clean_id = validate_release_id(release_id)?;
    let template_path = root
        .join("releases")
        .join(clean_id)
        .join("manifest.template.json");
    let bytes = fs::read(&template_path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn build_signed_envelope(
    config: &Config,
    signing_key: &SigningKey,
    mut template: ReleaseTemplate,
    now_ms: i64,
    device_hardware_revision: Option<&str>,
) -> Result<ManifestEnvelope> {
    if let Some(dev_hw) = device_hardware_revision
        && doso_ota::is_universal_hardware_revision(&template.manifest.hardware_revision)
    {
        // Rewrite universal ARM64 templates to the target device's concrete hardwareRevision
        // before Ed25519 signing so legacy on-robot doso-ota binaries verify seamlessly.
        template.manifest.hardware_revision = dev_hw.to_string();
    }
    if template.manifest.artifact_type == ArtifactType::ComponentRelease
        && template.manifest.component.as_deref().map(str::trim) == Some("ota")
        && template
            .manifest
            .systemd_unit
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
    {
        template.manifest.systemd_unit = Some(doso_ota::DEFAULT_OTA_UNIT.to_string());
    }
    let signed_url_ttl_ms = (config.signed_url_ttl_seconds.max(60) as i64).saturating_mul(1000);
    let template_ttl_ms = template
        .manifest
        .expires_at_ms
        .saturating_sub(template.manifest.issued_at_ms);
    let ttl_ms = if template_ttl_ms > 0 {
        template_ttl_ms.min(signed_url_ttl_ms)
    } else {
        signed_url_ttl_ms
    };
    let now_secs = now_ms / 1000;
    template.manifest.issued_at_ms = now_ms.saturating_sub(MANIFEST_CLOCK_SKEW_LEEWAY_MS);
    template.manifest.expires_at_ms = now_ms.saturating_add(ttl_ms);
    template.manifest.key_id = config.signing_key_id.clone();

    if !template.object_key.trim().is_empty() {
        template.manifest.artifact_url = oss_signed_url(config, &template.object_key, now_secs)?;
    } else if template.manifest.artifact_type != ArtifactType::ReleaseBundle {
        anyhow::bail!("release_object_key_missing");
    }

    if let (Some(delta), Some(delta_key)) =
        (&mut template.manifest.delta, &template.delta_object_key)
        && !delta_key.trim().is_empty()
    {
        delta.patch_url = oss_signed_url(config, delta_key, now_secs)?;
    }

    for item in &mut template.manifest.bundle_items {
        if let Some(key) = template.bundle_object_keys.get(&item.component)
            && !key.trim().is_empty()
        {
            item.artifact_url = oss_signed_url(config, key, now_secs)?;
        }
        if let (Some(delta), Some(dkey)) = (
            &mut item.delta,
            template
                .bundle_object_keys
                .get(&format!("{}:delta", item.component)),
        ) && !dkey.trim().is_empty()
        {
            delta.patch_url = oss_signed_url(config, dkey, now_secs)?;
        }
    }

    sign_manifest(&template.manifest, signing_key)
}

fn ensure_request(request: &StartRequest) -> Result<()> {
    validate_release_id(&request.release_id)?;
    ensure!(
        !request.idempotency_key.trim().is_empty() && request.idempotency_key.len() <= 128,
        "idempotency_key_invalid"
    );
    Ok(())
}

async fn require_bearer_auth(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let actual = req
        .headers()
        .get(header::AUTHORIZATION)
        .map(|value| value.as_bytes())
        .unwrap_or_default();
    let supplied: [u8; 32] = Sha256::digest(actual).into();
    if bool::from(state.expected_token_hash.ct_eq(&supplied)) {
        next.run(req).await
    } else {
        let mut response = error_response(StatusCode::UNAUTHORIZED, "unauthorized");
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
        response
    }
}

fn load_all_releases(root: &FsPath) -> Result<Vec<ReleaseSummary>> {
    let mut output = Vec::new();
    let releases_dir = root.join("releases");
    if !releases_dir.exists() {
        return Ok(output);
    }
    for entry in fs::read_dir(releases_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path().join("manifest.template.json");
        if !path.is_file() {
            continue;
        }
        let template: ReleaseTemplate = serde_json::from_slice(&fs::read(path)?)?;
        output.push(summary_with_object_keys(&template));
    }
    output.sort_by(|a, b| {
        a.sequence
            .cmp(&b.sequence)
            .then_with(|| a.release_id.cmp(&b.release_id))
    });
    Ok(output)
}

fn load_releases(root: &FsPath, device: &DeviceRecord) -> Result<Vec<ReleaseSummary>> {
    let mut output = Vec::new();
    let releases_dir = root.join("releases");
    if !releases_dir.exists() {
        return Ok(output);
    }
    for entry in fs::read_dir(releases_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path().join("manifest.template.json");
        if !path.is_file() {
            continue;
        }
        let template: ReleaseTemplate = serde_json::from_slice(&fs::read(path)?)?;
        if template.status.is_active()
            && template.manifest.model == device.model
            && doso_ota::hardware_revision_matches(
                &template.manifest.hardware_revision,
                &device.hardware_revision,
            )
        {
            output.push(summary_from_template(&template));
        }
    }
    output.sort_by_key(|release| release.sequence);
    Ok(output)
}

fn sign_manifest(manifest: &Manifest, key: &SigningKey) -> Result<ManifestEnvelope> {
    let payload = serde_json::to_vec(manifest)?;
    Ok(ManifestEnvelope {
        payload: URL_SAFE_NO_PAD.encode(&payload),
        signature: URL_SAFE_NO_PAD.encode(key.sign(&payload).to_bytes()),
    })
}

fn oss_signed_query(
    config: &Config,
    method: &str,
    object_key: &str,
    now_secs: i64,
) -> Result<String> {
    let bucket = config.oss_bucket.trim();
    let key = object_key.trim().trim_start_matches('/');
    ensure!(!bucket.is_empty(), "oss_bucket_empty");
    ensure!(
        !key.is_empty() && !key.contains("..") && !key.contains('?') && !key.contains('#'),
        "oss_object_key_invalid"
    );
    let expires = now_secs.saturating_add(config.signed_url_ttl_seconds as i64);
    let resource = format!("/{bucket}/{key}");
    let string_to_sign = format!("{method}\n\n\n{expires}\n{resource}");
    let mut mac = HmacSha1::new_from_slice(config.oss_access_key_secret.as_bytes())
        .map_err(|_| anyhow::anyhow!("oss_secret_invalid"))?;
    mac.update(string_to_sign.as_bytes());
    let signature = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    Ok(form_urlencoded::Serializer::new(String::new())
        .append_pair("OSSAccessKeyId", &config.oss_access_key_id)
        .append_pair("Expires", &expires.to_string())
        .append_pair("Signature", &signature)
        .finish())
}

/// Signs an Aliyun OSS GET URL using Unix timestamp in **seconds**.
///
/// For local loopback simulation/integration harnesses only (`http://127.0.0.1[:port]` or
/// `http://localhost[:port]`), emits a path-style loopback HTTP URL so local `doso-ota`
/// agents with `DOSO_OTA_ALLOW_HTTP=1` can fetch real signed artifacts without external OSS.
/// Non-loopback endpoints always use virtual-hosted HTTPS.
pub fn oss_signed_url(config: &Config, object_key: &str, now_secs: i64) -> Result<String> {
    let bucket = config.oss_bucket.trim();
    let raw_endpoint = config.oss_endpoint.trim();
    let key = object_key.trim().trim_start_matches('/');
    let query = oss_signed_query(config, "GET", key, now_secs)?;
    if let Ok(parsed) = url::Url::parse(raw_endpoint)
        && parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
    {
        let host = parsed.host_str().unwrap_or("127.0.0.1");
        let authority = match parsed.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        };
        return Ok(format!("http://{authority}/{bucket}/{key}?{query}"));
    }
    let endpoint = raw_endpoint
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    ensure!(!endpoint.is_empty(), "oss_endpoint_empty");
    Ok(format!("https://{bucket}.{endpoint}/{key}?{query}"))
}

fn load_jobs(root: &FsPath) -> Result<HashMap<String, Job>> {
    let mut jobs = HashMap::new();
    let directory = root.join("jobs");
    if !directory.exists() {
        return Ok(jobs);
    }
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let job: Job = serde_json::from_slice(&fs::read(path)?)?;
        jobs.insert(job.job_id.clone(), job);
    }
    Ok(jobs)
}

fn persist_job(root: &FsPath, job: &Job) -> Result<()> {
    atomic_write_json(&root.join("jobs").join(format!("{}.json", job.job_id)), job)
}

pub(crate) fn atomic_write_json<T: Serialize>(path: &FsPath, value: &T) -> Result<()> {
    let directory = path.parent().context("atomic_write_missing_parent")?;
    fs::create_dir_all(directory)?;
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let temp = directory.join(format!("{stem}.{}.tmp", Uuid::new_v4()));
    fs::write(&temp, serde_json::to_vec_pretty(value)?)?;
    let file = fs::OpenOptions::new().read(true).write(true).open(&temp)?;
    file.sync_all()?;
    drop(file);
    if let Err(error) = fs::rename(&temp, path) {
        if error.kind() != std::io::ErrorKind::PermissionDenied || !path.exists() {
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
        // Windows std::fs::rename cannot replace an existing file.
        fs::remove_file(path)?;
        fs::rename(&temp, path)?;
    }
    Ok(())
}

fn error_response(status: StatusCode, code: &str) -> Response {
    (status, Json(serde_json::json!({"error":{"code":code}}))).into_response()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use ed25519_dalek::pkcs8::EncodePrivateKey;
    use tower::ServiceExt;

    fn write_test_env(
        root: &FsPath,
        devices_json: serde_json::Value,
        template_manifest: serde_json::Value,
        object_key: &str,
        release_id: &str,
    ) -> (Config, SigningKey) {
        let key = SigningKey::from_bytes(&[11; 32]);
        let key_path = root.join("signing.key.pem");
        fs::write(
            &key_path,
            key.to_pkcs8_pem(ed25519_dalek::pkcs8::spki::der::pem::LineEnding::LF)
                .unwrap()
                .as_str(),
        )
        .unwrap();
        let registry_path = root.join("devices.json");
        fs::write(
            &registry_path,
            serde_json::to_vec_pretty(&devices_json).unwrap(),
        )
        .unwrap();

        let rel_dir = root.join("releases").join(release_id);
        fs::create_dir_all(&rel_dir).unwrap();
        fs::write(
            rel_dir.join("manifest.template.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "manifest": template_manifest,
                "objectKey": object_key
            }))
            .unwrap(),
        )
        .unwrap();

        let config = Config {
            root: root.to_path_buf(),
            device_registry: registry_path,
            verify_api_token: "test-bearer-token-1234567890".into(),
            signing_key_path: key_path,
            signing_key_id: "release-key-2026-01".into(),
            oss_bucket: "doso-ota-prod-shanghai".into(),
            oss_endpoint: "oss-cn-shanghai.aliyuncs.com".into(),
            oss_access_key_id: "ak-test".into(),
            oss_access_key_secret: "sk-secret-value".into(),
            signed_url_ttl_seconds: 1800,
            app_download_base_url: None,
            app_download_accel_prefix: None,
            rollout_auto_dispatch: false,
        };
        (config, key)
    }

    fn base_template_manifest(
        release_id: &str,
        issued_ms: i64,
        expires_ms: i64,
    ) -> serde_json::Value {
        serde_json::json!({
            "manifestVersion": 1,
            "releaseId": release_id,
            "channel": "qa",
            "sequence": 7,
            "version": "1.0.1-rust",
            "issuedAtMs": issued_ms,
            "expiresAtMs": expires_ms,
            "model": "THUNDER 01",
            "hardwareRevision": "rdk-s100p",
            "minimumBootloaderVersion": "1.0.0",
            "minimumBrainstemVersion": "1.0.0",
            "minimumBatteryPercent": 20,
            "artifactUrl": "https://placeholder.invalid/old",
            "artifactSizeBytes": 128,
            "artifactSha256": Manifest::artifact_hash(b"dummy-bundle"),
            "keyId": "old-key",
            "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 15000 }
        })
    }

    #[test]
    fn signs_oss_url_without_exposing_secret() {
        let config = Config {
            root: PathBuf::from("."),
            device_registry: PathBuf::from("devices.json"),
            verify_api_token: "x".repeat(32),
            signing_key_path: PathBuf::from("key.pem"),
            signing_key_id: "k".into(),
            oss_bucket: "doso-ota".into(),
            oss_endpoint: "oss-cn-shanghai.aliyuncs.com".into(),
            oss_access_key_id: "ak".into(),
            oss_access_key_secret: "secret".into(),
            signed_url_ttl_seconds: 600,
            app_download_base_url: None,
            app_download_accel_prefix: None,
            rollout_auto_dispatch: false,
        };
        let url = oss_signed_url(&config, "firmware/qa/a.bundle", 1_700_000_000).unwrap();
        assert!(
            url.starts_with("https://doso-ota.oss-cn-shanghai.aliyuncs.com/firmware/qa/a.bundle?")
        );
        assert!(url.contains("Expires=1700000600"));
        assert!(!url.contains("secret"));

        // Loopback HTTP endpoint emits path-style http://127.0.0.1:<port>/<bucket>/<key>?...
        let mut loopback_cfg = config.clone();
        loopback_cfg.oss_endpoint = "http://127.0.0.1:19000".into();
        let local_url =
            oss_signed_url(&loopback_cfg, "firmware/qa/a.bundle", 1_700_000_000).unwrap();
        assert!(
            local_url.starts_with("http://127.0.0.1:19000/doso-ota/firmware/qa/a.bundle?"),
            "local_url={local_url}"
        );
        assert!(local_url.contains("Signature="));

        // Non-loopback http:// endpoints are still strictly forced to HTTPS virtual-hosted style
        let mut remote_http_cfg = config;
        remote_http_cfg.oss_endpoint = "http://oss-cn-shanghai.aliyuncs.com".into();
        let remote_url =
            oss_signed_url(&remote_http_cfg, "firmware/qa/a.bundle", 1_700_000_000).unwrap();
        assert!(
            remote_url
                .starts_with("https://doso-ota.oss-cn-shanghai.aliyuncs.com/firmware/qa/a.bundle?"),
            "remote_url={remote_url}"
        );
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("doso-release-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &FsPath {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn start_job_uses_unix_seconds_for_oss_and_refreshes_stale_manifest_ttl() {
        let dir = TestDir::new();
        // Template authored in the distant past with a 10-minute TTL (600_000 ms).
        let stale_issued = 1_700_000_000_000i64;
        let stale_expires = stale_issued + 600_000;
        let (config, key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            base_template_manifest("rel-1", stale_issued, stale_expires),
            "firmware/qa/rel-1/brainstem.tar.gz",
            "rel-1",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let before_ms = now_ms();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dev-1/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "rel-1",
                            "idempotencyKey": "idem-oss-ttl"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let after_ms = now_ms();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let job: Job = serde_json::from_slice(&body).unwrap();
        let manifest = job.manifest.decode(&key.verifying_key()).unwrap();

        // Bug 2: manifest issuedAtMs/expiresAtMs refreshed dynamically with clock-skew leeway.
        assert!(
            manifest.issued_at_ms >= before_ms - MANIFEST_CLOCK_SKEW_LEEWAY_MS
                && manifest.issued_at_ms <= after_ms - MANIFEST_CLOCK_SKEW_LEEWAY_MS
        );
        assert!(
            manifest.expires_at_ms >= before_ms + 600_000
                && manifest.expires_at_ms <= after_ms + 600_000
        );
        assert_eq!(manifest.key_id, "release-key-2026-01");

        // Bug 1: OSS URL Expires must be ~10-digit Unix seconds (now_sec + 1800), never milliseconds!
        let parsed = url::Url::parse(&manifest.artifact_url).unwrap();
        let expires_str = parsed
            .query_pairs()
            .find(|(k, _)| k == "Expires")
            .map(|(_, v)| v.into_owned())
            .expect("Expires query parameter present");
        let expires_val: i64 = expires_str.parse().unwrap();
        let expected_min = before_ms / 1000 + 1800;
        let expected_max = after_ms / 1000 + 1800;
        assert!(
            expires_val >= expected_min && expires_val <= expected_max,
            "Expires={expires_val} expected in [{expected_min}, {expected_max}] (seconds, not ms)"
        );
        assert!(expires_val < 10_000_000_000);
    }

    #[tokio::test]
    async fn devices_json_hot_reloads_and_agent_next_job_report_lifecycle_works() {
        let dir = TestDir::new();
        let mut policy_manifest = base_template_manifest("pol-1", 0, 0);
        policy_manifest["artifactType"] = serde_json::json!("policy_package");
        policy_manifest["policySlot"] = serde_json::json!("flat");
        policy_manifest["shadowFrames"] = serde_json::json!(50);
        policy_manifest["activate"] = serde_json::json!(true);

        // Start with empty registry — Bug 3 checks hot reload without restarting router!
        let (config, key) = write_test_env(
            dir.path(),
            serde_json::json!({}),
            policy_manifest,
            "firmware/qa/pol-1/policy.tar.gz",
            "pol-1",
        );
        let registry_path = config.device_registry.clone();
        let token = config.verify_api_token.clone();
        let root = config.root.clone();
        let app = build_router(config).unwrap();

        // Unknown device returns 404 before hot-reload.
        let r0 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/dev-hot/firmware/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r0.status(), StatusCode::NOT_FOUND);

        // Dynamically add device to devices.json on disk (no restart!).
        fs::write(
            &registry_path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "dev-hot": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }))
            .unwrap(),
        )
        .unwrap();

        // Releases endpoint sees the new device & returns dual-channel policy metadata.
        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/dev-hot/firmware/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let rels: Vec<ReleaseSummary> = serde_json::from_slice(
            &axum::body::to_bytes(r1.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rels.len(), 1);
        assert_eq!(rels[0].artifact_type, ArtifactType::PolicyPackage);
        assert_eq!(rels[0].policy_slot.as_deref(), Some("flat"));

        // No queued job yet -> agent next-job returns 204 No Content.
        let r_empty = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/dev-hot/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_empty.status(), StatusCode::NO_CONTENT);

        // Create job via operator endpoint.
        let r_start = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dev-hot/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "pol-1",
                            "idempotencyKey": "idem-pol-1"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_start.status(), StatusCode::ACCEPTED);
        let created: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_start.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        // Agent polls next-job -> gets freshly signed manifest with valid OSS seconds expiry.
        let r_next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/dev-hot/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_next.status(), StatusCode::OK);
        let next_job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_next.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(next_job.job_id, created.job_id);
        let decoded = next_job.manifest.decode(&key.verifying_key()).unwrap();
        assert_eq!(decoded.artifact_type, ArtifactType::PolicyPackage);
        assert_eq!(decoded.policy_slot.as_deref(), Some("flat"));
        assert!(decoded.expires_at_ms > decoded.issued_at_ms);

        // Agent reports downloading, then succeeded.
        let r_dl = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/dev-hot/jobs/{}/report",
                        created.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "phase": "downloading",
                            "bytes_downloaded": 64,
                            "current_version": "1.0.0-rust"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dl.status(), StatusCode::OK);

        let r_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/dev-hot/jobs/{}/report",
                        created.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "phase": "succeeded",
                            "bytesDownloaded": 128,
                            "currentVersion": "1.0.1-rust",
                            "message": "policy activated"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ok.status(), StatusCode::OK);
        let final_job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_ok.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(final_job.phase, "succeeded");
        assert_eq!(final_job.bytes_downloaded, 128);
        assert_eq!(final_job.current_version.as_deref(), Some("1.0.1-rust"));
        assert_eq!(final_job.message.as_deref(), Some("policy activated"));

        // Persisted job file on disk reflects final state.
        let disk_job: Job = serde_json::from_slice(
            &fs::read(root.join("jobs").join(format!("{}.json", created.job_id))).unwrap(),
        )
        .unwrap();
        assert_eq!(disk_job.phase, "succeeded");
        assert_eq!(disk_job.bytes_downloaded, 128);

        // Terminal job cannot be revived to another phase (409).
        let r_revive = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/dev-hot/jobs/{}/report",
                        created.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"phase":"failed"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_revive.status(), StatusCode::CONFLICT);

        // After completion, next-job returns 204 No Content.
        let r_done = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/dev-hot/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_done.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn android_apk_ota_publish_and_latest_check_works() {
        let dir = TestDir::new();
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({}),
            base_template_manifest("rel-1", 0, 0),
            "firmware/qa/rel-1/brainstem.tar.gz",
            "rel-1",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        // No APK published yet -> 404.
        let r_missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/latest?channel=prod&version_code=100")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_missing.status(), StatusCode::NOT_FOUND);

        let apk_sha = Manifest::artifact_hash(b"fake-android-apk-bytes");
        let publish_payload = serde_json::to_vec(&serde_json::json!({
            "channel": "prod",
            "versionName": "1.2.0",
            "versionCode": 120,
            "minSupportedCode": 110,
            "mandatory": false,
            "changelog": "新增机器狗运动策略 OTA 管理",
            "apkSha256": apk_sha,
            "apkSizeBytes": 42000000,
            "objectKey": "apps/android/prod/doso-1.2.0.apk"
        }))
        .unwrap();

        // Publish without Bearer -> 401.
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/apps/android/releases")
                    .header("content-type", "application/json")
                    .body(Body::from(publish_payload.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // Publish with Bearer -> 200.
        let r_pub = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/apps/android/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(publish_payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pub.status(), StatusCode::OK);

        // Client on version_code=100 (< minSupportedCode 110) -> updateAvailable=true, forceUpdate=true, signed OSS URL.
        let r_old = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/latest?channel=prod&version_code=100")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_old.status(), StatusCode::OK);
        let old_resp: AndroidAppLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_old.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(old_resp.update_available);
        assert!(old_resp.force_update);
        assert_eq!(old_resp.version_name, "1.2.0");
        assert!(old_resp
            .download_url
            .starts_with("https://doso-ota-prod-shanghai.oss-cn-shanghai.aliyuncs.com/apps/android/prod/doso-1.2.0.apk?"));
        assert!(!old_resp.download_url.contains("sk-secret-value"));

        // Client already on version_code=120 -> updateAvailable=false, forceUpdate=false.
        let r_cur = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/latest?channel=prod&version_code=120")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_cur.status(), StatusCode::OK);
        let cur_resp: AndroidAppLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_cur.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!cur_resp.update_available);
        assert!(!cur_resp.force_update);
    }

    #[tokio::test]
    async fn device_status_and_policy_inventory_roundtrip_works() {
        let dir = TestDir::new();
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "SUNRISE-S100P-RUST-013": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            base_template_manifest("rel-1", 0, 0),
            "firmware/qa/rel-1/brainstem.tar.gz",
            "rel-1",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let report_body = serde_json::to_vec(&serde_json::json!({
            "bootId": "boot-001",
            "firmwareVersion": "v0.0.1",
            "releaseId": "v0.0.1",
            "brainstemReady": true,
            "strategyReady": true,
            "canReadOnly": true,
            "activeProfile": "flat_w5",
            "slots": { "flat": "flat_w5", "stairs": "stairs_cts_v39" },
            "policies": [
                { "name": "flat_w5", "sha256": "abc123", "warmupUs": 45, "goldenSteps": 1, "goldenMaxErr": 0.0 }
            ],
            "rtLoop": { "maxTickUs": 50, "maxJitterUs": 75, "maxMutexWaitUs": 0, "ticks": 1000 }
        }))
        .unwrap();

        let r_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/agent/devices/SUNRISE-S100P-RUST-013/status")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(report_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_post.status(), StatusCode::OK);

        let r_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/SUNRISE-S100P-RUST-013/status")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_get.status(), StatusCode::OK);
        let rec: DeviceStatusRecord = serde_json::from_slice(
            &axum::body::to_bytes(r_get.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rec.firmware_version.as_deref(), Some("v0.0.1"));
        assert_eq!(rec.active_profile.as_deref(), Some("flat_w5"));
        assert_eq!(
            rec.slots.get("stairs").map(String::as_str),
            Some("stairs_cts_v39")
        );
        assert_eq!(rec.policies.len(), 1);
        assert!(rec.last_seen_age_ms.is_some());

        let r_list = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/status")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_list.status(), StatusCode::OK);
        let list: Vec<DeviceStatusRecord> = serde_json::from_slice(
            &axum::body::to_bytes(r_list.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].device_id, "SUNRISE-S100P-RUST-013");
    }

    #[test]
    fn device_bucket_is_deterministic_and_within_1_to_100() {
        let b1 = device_bucket("ro-2026-001", "dog-013");
        let b2 = device_bucket("ro-2026-001", "dog-013");
        assert_eq!(b1, b2);
        assert!((1..=100).contains(&b1));

        let mut in_half = 0usize;
        for i in 0..200 {
            let b = device_bucket("ro-dist-check", &format!("dev-{i:04}"));
            assert!((1..=100).contains(&b));
            if b <= 50 {
                in_half += 1;
            }
        }
        // Reasonable spread around 50% across 200 devices.
        assert!((70..=130).contains(&in_half), "in_half={in_half}");
    }

    #[tokio::test]
    async fn canary_rollout_auto_assign_promote_and_circuit_breaker_on_rollback() {
        let dir = TestDir::new();
        // Mix of legacy record (omitting ring/tags -> defaults to prod/[]) and ringed/tagged devices.
        let devices = serde_json::json!({
            "canary-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary", "tags": ["dog3", "rdk-s100p"] },
            "canary-2": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary", "tags": ["dog3"] },
            "prod-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "prod", "tags": ["dog3"] },
            "prod-2": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "prod", "tags": ["dog3"] },
            "prod-legacy": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
        });
        let mut stable_m = base_template_manifest("rel-canary-1", 0, 0);
        stable_m["channel"] = serde_json::json!("stable");
        let (mut config, _key) = write_test_env(
            dir.path(),
            devices,
            stable_m,
            "firmware/stable/rel-canary-1/brainstem.tar.gz",
            "rel-canary-1",
        );
        config.rollout_auto_dispatch = true;
        let token = config.verify_api_token.clone();
        let app = build_router(config.clone()).unwrap();

        let create_body = serde_json::to_vec(&serde_json::json!({
            "rolloutId": "ro-test-001",
            "releaseId": "rel-canary-1",
            "targetModel": "THUNDER 01",
            "targetHardwareRevision": "rdk-s100p",
            "targetTags": ["dog3"],
            "stages": [
                { "name": "canary", "ring": "canary", "percent": 100, "maxDevices": 1, "bakeSeconds": 0, "autoPromote": false },
                { "name": "prod-100", "ring": "prod", "percent": 100, "bakeSeconds": 0, "autoPromote": false }
            ],
            "circuitBreaker": { "maxFailureCount": 1, "maxFailureRate": 0.05 }
        }))
        .unwrap();

        // Unauthorized create -> 401.
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header("content-type", "application/json")
                    .body(Body::from(create_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // Create rollout -> 201 Created, Stage 0 active.
        let r_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_create.status(), StatusCode::CREATED);
        let created: RolloutView = serde_json::from_slice(
            &axum::body::to_bytes(r_create.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(created.campaign.rollout_id, "ro-test-001");
        assert_eq!(created.campaign.status, RolloutStatus::Active);
        assert_eq!(created.campaign.current_stage_index, 0);

        // Prod device polling during canary Stage 0 gets 204 No Content.
        let r_prod_early = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/prod-1/firmware/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_prod_early.status(), StatusCode::NO_CONTENT);

        // Canary-1 polls -> auto-scheduled job!
        let r_c1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/canary-1/firmware/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_c1.status(), StatusCode::OK);
        let c1_job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_c1.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(c1_job.rollout_id.as_deref(), Some("ro-test-001"));

        // Canary-2 blocked by Stage 0 maxDevices=1 -> 204 No Content.
        let r_c2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/canary-2/firmware/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_c2.status(), StatusCode::NO_CONTENT);

        // Canary-1 reports waiting_safe_window, then succeeded.
        let r_wait = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/devices/canary-1/firmware/jobs/{}/report",
                        c1_job.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"phase":"waiting_safe_window","message":"cms_state_not_grounded: walking"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_wait.status(), StatusCode::OK);

        let r_view_wait = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/rollouts/ro-test-001")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let view_wait: RolloutView = serde_json::from_slice(
            &axum::body::to_bytes(r_view_wait.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(view_wait.stage_counts[0].waiting_safe_window, 1);

        let r_c1_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/devices/canary-1/firmware/jobs/{}/report",
                        c1_job.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"phase":"succeeded"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_c1_ok.status(), StatusCode::OK);

        // Manually promote to Stage 1 (prod-100).
        let r_prom = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts/ro-test-001/promote")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_prom.status(), StatusCode::OK);
        let promoted: RolloutView = serde_json::from_slice(
            &axum::body::to_bytes(r_prom.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(promoted.campaign.current_stage_index, 1);

        // prod-legacy lacks tag "dog3" -> 204 No Content.
        let r_legacy = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/prod-legacy/firmware/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_legacy.status(), StatusCode::NO_CONTENT);

        // prod-1 polls -> auto-assigned job!
        let r_p1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/prod-1/firmware/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_p1.status(), StatusCode::OK);
        let p1_job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_p1.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        // prod-1 reports rolled_back -> Circuit Breaker trips immediately to PausedCircuitOpen!
        let r_rb = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/devices/prod-1/firmware/jobs/{}/report",
                        p1_job.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"phase":"rolled_back","message":"health_timeout"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rb.status(), StatusCode::OK);

        let r_tripped = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/rollouts/ro-test-001")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let tripped: RolloutView = serde_json::from_slice(
            &axum::body::to_bytes(r_tripped.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tripped.campaign.status, RolloutStatus::PausedCircuitOpen);
        assert!(tripped.circuit_breaker_state.open);
        assert_eq!(tripped.circuit_breaker_state.failure_count, 1);

        // prod-2 polling AFTER circuit opens MUST receive 204 No Content!
        let r_p2_blocked = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/prod-2/firmware/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_p2_blocked.status(), StatusCode::NO_CONTENT);

        // Resume -> Pause -> Abort lifecycle works & persists across router restart.
        let r_resume = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts/ro-test-001/resume")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_resume.status(), StatusCode::OK);

        let r_pause = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts/ro-test-001/pause")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pause.status(), StatusCode::OK);

        let r_abort = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts/ro-test-001/abort")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_abort.status(), StatusCode::OK);

        // Reload fresh router from disk and verify list returns persisted aborted rollout.
        let reloaded = build_router(config).unwrap();
        let r_list = reloaded
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/rollouts")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_list.status(), StatusCode::OK);
        let views: Vec<RolloutView> = serde_json::from_slice(
            &axum::body::to_bytes(r_list.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].campaign.status, RolloutStatus::Aborted);
    }

    #[tokio::test]
    async fn rollout_auto_promotes_and_completes_when_bake_elapsed_with_zero_failures() {
        let dir = TestDir::new();
        let devices = serde_json::json!({
            "canary-a": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary", "tags": [] },
            "prod-a": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "prod", "tags": [] }
        });
        let mut stable_m = base_template_manifest("rel-auto-1", 0, 0);
        stable_m["channel"] = serde_json::json!("stable");
        let (mut config, _key) = write_test_env(
            dir.path(),
            devices,
            stable_m,
            "firmware/stable/rel-auto-1/brainstem.tar.gz",
            "rel-auto-1",
        );
        config.rollout_auto_dispatch = true;
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let create_body = serde_json::to_vec(&serde_json::json!({
            "rolloutId": "ro-auto-001",
            "releaseId": "rel-auto-1",
            "stages": [
                { "name": "canary", "ring": "canary", "percent": 100, "bakeSeconds": 0, "autoPromote": true },
                { "name": "prod-all", "ring": "prod", "percent": 100, "bakeSeconds": 0, "autoPromote": true }
            ]
        }))
        .unwrap();
        let r_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_create.status(), StatusCode::CREATED);

        // Canary-a polls and succeeds -> auto-promotes to Stage 1!
        let r_c = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/canary-a/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_c.status(), StatusCode::OK);
        let job_c: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_c.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let r_c_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/canary-a/jobs/{}/report",
                        job_c.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"phase":"succeeded"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_c_ok.status(), StatusCode::OK);

        let r_mid = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/rollouts/ro-auto-001")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let mid: RolloutView = serde_json::from_slice(
            &axum::body::to_bytes(r_mid.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(mid.campaign.current_stage_index, 1);
        assert_eq!(mid.campaign.status, RolloutStatus::Active);

        // Prod-a polls and succeeds -> auto-completes rollout!
        let r_p = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/prod-a/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_p.status(), StatusCode::OK);
        let job_p: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_p.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let r_p_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/prod-a/jobs/{}/report",
                        job_p.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"phase":"succeeded"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_p_ok.status(), StatusCode::OK);

        let r_end = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/rollouts/ro-auto-001")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let end: RolloutView = serde_json::from_slice(
            &axum::body::to_bytes(r_end.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(end.campaign.status, RolloutStatus::Completed);
    }

    #[tokio::test]
    async fn release_bundle_signs_bundle_items_without_bucket_root_url() {
        let dir = TestDir::new();
        let bundle_manifest = serde_json::json!({
            "manifestVersion": 1,
            "releaseId": "rel-bundle-1",
            "channel": "qa",
            "sequence": 10,
            "version": "2.0.0",
            "issuedAtMs": 0,
            "expiresAtMs": 0,
            "model": "THUNDER 01",
            "hardwareRevision": "rdk-s100p",
            "minimumBootloaderVersion": "0.0.1",
            "minimumBrainstemVersion": "0.0.1",
            "minimumBatteryPercent": 20,
            "artifactUrl": "",
            "artifactSizeBytes": 0,
            "artifactSha256": "",
            "keyId": "old-key",
            "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 15000 },
            "artifactType": "release_bundle",
            "bundleItems": [
                {
                    "component": "brainstem",
                    "version": "1.2.0",
                    "artifactUrl": "https://placeholder.invalid/brainstem",
                    "artifactSizeBytes": 10,
                    "artifactSha256": Manifest::artifact_hash(b"0123456789")
                },
                {
                    "component": "cloud-link",
                    "version": "0.4.0",
                    "artifactUrl": "https://placeholder.invalid/cloud-link",
                    "artifactSizeBytes": 10,
                    "artifactSha256": Manifest::artifact_hash(b"abcdefghij"),
                    "requires": { "brainstem": "1.2.0" }
                }
            ]
        });
        let (config, key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            bundle_manifest,
            "",
            "rel-bundle-1",
        );
        fs::write(
            dir.path()
                .join("releases")
                .join("rel-bundle-1")
                .join("manifest.template.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "manifest": serde_json::from_slice::<serde_json::Value>(
                    &fs::read(
                        dir.path()
                            .join("releases")
                            .join("rel-bundle-1")
                            .join("manifest.template.json")
                    )
                    .unwrap()
                )
                .unwrap()["manifest"],
                "objectKey": "",
                "bundleObjectKeys": {
                    "brainstem": "firmware/qa/rel-bundle-1/brainstem.tar.gz",
                    "cloud-link": "components/qa/rel-bundle-1/cloud-link.tar.gz"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dev-1/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"releaseId":"rel-bundle-1","idempotencyKey":"idem-bundle-1"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        let job: Job = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let decoded = job.manifest.decode(&key.verifying_key()).unwrap();
        assert_eq!(decoded.artifact_type, ArtifactType::ReleaseBundle);
        assert!(decoded.artifact_url.is_empty());
        assert!(
            decoded.bundle_items[0]
                .artifact_url
                .starts_with("https://doso-ota-prod-shanghai.oss-cn-shanghai.aliyuncs.com/firmware/qa/rel-bundle-1/brainstem.tar.gz?")
        );
        assert!(
            decoded.bundle_items[1]
                .artifact_url
                .starts_with("https://doso-ota-prod-shanghai.oss-cn-shanghai.aliyuncs.com/components/qa/rel-bundle-1/cloud-link.tar.gz?")
        );
        let profile = doso_ota::DeviceProfile {
            device_id: "dev-1".into(),
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "1.0.0".into(),
            current_version: "1.0.0".into(),
            active_slot: doso_ota::Slot::A,
            battery_percent: 90,
            online: true,
            task_running: false,
            component_versions: BTreeMap::new(),
        };
        decoded.validate(now_ms(), &profile, 0).unwrap();
    }

    #[tokio::test]
    async fn empty_canary_stage_does_not_auto_promote_and_bake_waits_after_completion() {
        let dir = TestDir::new();
        let devices = serde_json::json!({
            "prod-only": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "prod" }
        });
        let mut stable_m = base_template_manifest("rel-empty-stage", 0, 0);
        stable_m["channel"] = serde_json::json!("stable");
        let (mut config, _key) = write_test_env(
            dir.path(),
            devices,
            stable_m,
            "firmware/stable/rel-empty-stage/brainstem.tar.gz",
            "rel-empty-stage",
        );
        config.rollout_auto_dispatch = true;
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let r_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "rolloutId": "ro-no-empty-skip",
                            "releaseId": "rel-empty-stage",
                            "stages": [
                                { "name": "canary", "ring": "canary", "percent": 100, "bakeSeconds": 0, "autoPromote": true },
                                { "name": "prod", "ring": "prod", "percent": 100, "bakeSeconds": 0, "autoPromote": true }
                            ]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_create.status(), StatusCode::CREATED);

        // Prod device must NOT receive job when canary stage has 0 eligible devices.
        let r_prod = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/prod-only/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_prod.status(), StatusCode::NO_CONTENT);

        let r_view = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/rollouts/ro-no-empty-skip")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let view: RolloutView = serde_json::from_slice(
            &axum::body::to_bytes(r_view.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(view.campaign.current_stage_index, 0);
        assert_eq!(view.campaign.status, RolloutStatus::Active);

        // Unit check: bakeSeconds > 0 waits after device completion timestamp.
        let mut campaign = view.campaign;
        campaign.stages[0].ring = "prod".into();
        campaign.stages[0].bake_seconds = 60;
        campaign.stage_started_at_ms = 1_000;
        campaign.device_states.insert(
            "prod-only".into(),
            RolloutDeviceState {
                device_id: "prod-only".into(),
                stage_index: 0,
                job_id: "j1".into(),
                phase: "succeeded".into(),
                assigned_at_ms: 50_000,
                updated_at_ms: 100_000,
                message: None,
            },
        );
        let reg = HashMap::from([(
            "prod-only".into(),
            DeviceRecord {
                model: "THUNDER 01".into(),
                hardware_revision: "rdk-s100p".into(),
                enabled: true,
                ring: "prod".into(),
                tags: vec![],
            },
        )]);
        assert!(!maybe_auto_promote(&mut campaign, &reg, 159_999));
        assert!(maybe_auto_promote(&mut campaign, &reg, 160_000));
        assert_eq!(campaign.current_stage_index, 1);
    }

    #[tokio::test]
    async fn cancel_rollout_job_syncs_rollout_state_and_guards_terminal_cancel() {
        let dir = TestDir::new();
        let devices = serde_json::json!({
            "canary-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary" }
        });
        let (mut config, _key) = write_test_env(
            dir.path(),
            devices,
            base_template_manifest("rel-cancel-1", 0, 0),
            "firmware/qa/rel-cancel-1/brainstem.tar.gz",
            "rel-cancel-1",
        );
        config.rollout_auto_dispatch = true;
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        // Unauthorized request returns WWW-Authenticate: Bearer.
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/rollouts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            r_unauth.headers().get("www-authenticate").unwrap(),
            "Bearer"
        );

        // Idempotency key conflict returns 409.
        let r_start = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/canary-1/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"releaseId":"rel-cancel-1","idempotencyKey":"idem-fixed"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_start.status(), StatusCode::ACCEPTED);
        let manual_job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_start.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        let r_conflict = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/canary-1/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"releaseId":"rel-other","idempotencyKey":"idem-fixed"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_conflict.status(), StatusCode::CONFLICT);

        // Cancel manual job so canary-1 is free for rollout assignment.
        let r_cancel_manual = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/devices/canary-1/firmware/jobs/{}/cancel",
                        manual_job.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_cancel_manual.status(), StatusCode::OK);

        // Create rollout and assign job to canary-1.
        let r_ro = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "rolloutId": "ro-cancel-sync",
                            "releaseId": "rel-cancel-1",
                            "stages": [
                                { "name": "canary", "ring": "canary", "percent": 100, "bakeSeconds": 0, "autoPromote": false }
                            ]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ro.status(), StatusCode::CREATED);

        let r_next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/canary-1/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_next.status(), StatusCode::OK);
        let ro_job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_next.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        // Transition to waiting_safe_window, then cancel -> rollout device state updates to cancelled!
        let r_wait = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/canary-1/jobs/{}/report",
                        ro_job.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"phase":"waiting_safe_window"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_wait.status(), StatusCode::OK);

        let r_cancel = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/devices/canary-1/firmware/jobs/{}/cancel",
                        ro_job.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_cancel.status(), StatusCode::OK);

        let r_view = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/rollouts/ro-cancel-sync")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let view: RolloutView = serde_json::from_slice(
            &axum::body::to_bytes(r_view.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(view.stage_counts[0].in_progress, 0);
        assert_eq!(view.stage_counts[0].waiting_safe_window, 0);
        assert_eq!(view.campaign.device_states["canary-1"].phase, "cancelled");
    }

    #[tokio::test]
    async fn unauthenticated_post_routes_reject_with_401_before_body_extraction() {
        let dir = TestDir::new();
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            base_template_manifest("rel-auth-1", 0, 0),
            "firmware/qa/rel-auth-1/brainstem.tar.gz",
            "rel-auth-1",
        );
        let app = build_router(config).unwrap();

        let post_paths = [
            "/v1/releases",
            "/v1/rollouts",
            "/v1/devices/dev-1/firmware/jobs",
            "/v1/apps/android/releases",
            "/v1/agent/devices/dev-1/status",
            "/v1/agent/devices/dev-1/jobs/job-1/report",
            "/v1/devices/dev-1/firmware/jobs/job-1/report",
            "/v1/devices/dev-1/firmware/jobs/job-1/cancel",
            "/v1/rollouts/ro-1/promote",
            "/v1/rollouts/ro-1/pause",
            "/v1/rollouts/ro-1/resume",
            "/v1/rollouts/ro-1/abort",
        ];

        for path in post_paths {
            // Invalid empty JSON object must return 401 (never 422 schema leak).
            let r_json = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .header("content-type", "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_json.status(), StatusCode::UNAUTHORIZED, "path={path}");
            assert_eq!(r_json.headers().get("www-authenticate").unwrap(), "Bearer");

            // Missing Content-Type must return 401 (never 415).
            let r_no_ct = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_no_ct.status(), StatusCode::UNAUTHORIZED, "path={path}");
        }

        // Public endpoints remain reachable without Authorization.
        let r_health = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_health.status(), StatusCode::OK);

        let r_android = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/latest?channel=prod&version_code=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_android.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn register_release_persists_lists_dispatches_and_enforces_immutability() {
        let dir = TestDir::new();
        let (config, key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            base_template_manifest("rel-seed", 0, 0),
            "firmware/qa/rel-seed/brainstem.tar.gz",
            "rel-seed",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let mut next_manifest = base_template_manifest("rel-http-004", 0, 1_800_000);
        next_manifest["sequence"] = serde_json::json!(8);
        let body_json = serde_json::json!({
            "manifest": next_manifest,
            "objectKey": "/firmware/qa/rel-http-004/brainstem.tar.gz"
        });

        // 1. Register new release -> 201 Created.
        let r_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body_json).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_create.status(), StatusCode::CREATED);
        let created: ReleaseSummary = serde_json::from_slice(
            &axum::body::to_bytes(r_create.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(created.release_id, "rel-http-004");
        assert_eq!(created.sequence, 8);

        // 2. Idempotent retry with identical payload -> 200 OK.
        let r_retry = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body_json).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_retry.status(), StatusCode::OK);

        // 3. Mutating an existing releaseId -> 409 Conflict (immutability).
        let mut tampered = body_json.clone();
        tampered["manifest"]["artifactSha256"] =
            serde_json::json!(Manifest::artifact_hash(b"different-bytes"));
        let r_conflict = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&tampered).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_conflict.status(), StatusCode::CONFLICT);

        // 4. Listed by GET /v1/releases and immediately dispatchable to dev-1.
        let r_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_list.status(), StatusCode::OK);
        let all: Vec<ReleaseSummary> = serde_json::from_slice(
            &axum::body::to_bytes(r_list.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(all.iter().any(|r| r.release_id == "rel-http-004"));

        let r_job = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dev-1/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "rel-http-004",
                            "idempotencyKey": "idem-http-004"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_job.status(), StatusCode::ACCEPTED);
        let job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_job.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let decoded = job.manifest.decode(&key.verifying_key()).unwrap();
        assert_eq!(decoded.release_id, "rel-http-004");
        assert!(
            decoded
                .artifact_url
                .contains("/firmware/qa/rel-http-004/brainstem.tar.gz?")
        );
    }

    #[tokio::test]
    async fn register_release_rejects_traversal_and_invalid_fields() {
        let dir = TestDir::new();
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({}),
            base_template_manifest("rel-seed", 0, 0),
            "firmware/qa/rel-seed/brainstem.tar.gz",
            "rel-seed",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let bad_cases = vec![
            serde_json::json!({
                "manifest": base_template_manifest("../escape", 0, 0),
                "objectKey": "firmware/qa/x/a.tar.gz"
            }),
            serde_json::json!({
                "manifest": base_template_manifest("rel-bad-key", 0, 0),
                "objectKey": "firmware/../../secret"
            }),
            serde_json::json!({
                "manifest": {
                    "manifestVersion": 1,
                    "releaseId": "rel-bad-sha",
                    "channel": "qa",
                    "sequence": 1,
                    "version": "0.0.4",
                    "issuedAtMs": 0,
                    "expiresAtMs": 0,
                    "model": "THUNDER 01",
                    "hardwareRevision": "rdk-s100p",
                    "minimumBootloaderVersion": "1.0.0",
                    "minimumBrainstemVersion": "1.0.0",
                    "minimumBatteryPercent": 20,
                    "artifactUrl": "",
                    "artifactSizeBytes": 100,
                    "artifactSha256": "not-a-sha",
                    "keyId": "k",
                    "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 15000 }
                },
                "objectKey": "firmware/qa/rel-bad-sha/a.tar.gz"
            }),
        ];

        for payload in bad_cases {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/releases")
                        .header("authorization", format!("Bearer {token}"))
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&payload).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn devices_crud_overlay_persists_hot_updates_and_respects_delete() {
        let dir = TestDir::new();
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "seed-dog": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary" }
            }),
            base_template_manifest("rel-seed", 0, 0),
            "firmware/qa/rel-seed/brainstem.tar.gz",
            "rel-seed",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let r_put = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/v1/devices/new-dog-002")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "model": "THUNDER 01",
                            "hardwareRevision": "rdk-s100p",
                            "enabled": true,
                            "ring": "prod",
                            "tags": ["batch1", "batch1", "shanghai"]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_put.status(), StatusCode::OK);

        let r_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_list.status(), StatusCode::OK);
        let list: Vec<DeviceEntry> = serde_json::from_slice(
            &axum::body::to_bytes(r_list.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list.len(), 2);
        let added = list.iter().find(|d| d.device_id == "new-dog-002").unwrap();
        assert_eq!(added.ring, "prod");
        assert_eq!(added.tags, vec!["batch1", "shanghai"]);

        let r_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v1/devices/seed-dog")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_del.status(), StatusCode::OK);

        let r_rel = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/seed-dog/firmware/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rel.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn create_bundle_release_assembles_components_and_signs_for_dispatch() {
        let dir = TestDir::new();
        let (config, key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            base_template_manifest("rel-bs-1", 0, 0),
            "firmware/qa/rel-bs-1/brainstem.tar.gz",
            "rel-bs-1",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let mut voice_m = base_template_manifest("rel-voice-1", 0, 0);
        voice_m["artifactType"] = serde_json::json!("component_release");
        voice_m["component"] = serde_json::json!("voice");
        voice_m["version"] = serde_json::json!("0.5.0");
        voice_m["sequence"] = serde_json::json!(8);
        let r_reg = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "manifest": voice_m,
                            "objectKey": "components/voice/qa/rel-voice-1/voice.tar.gz"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_reg.status(), StatusCode::CREATED);

        let r_bundle = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases/bundle")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "bundle-1.0.0-stable",
                            "version": "1.0.0",
                            "sequence": 30,
                            "channel": "stable",
                            "sourceReleaseIds": ["rel-bs-1", "rel-voice-1"]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bundle.status(), StatusCode::CREATED);
        let summary: ReleaseSummary = serde_json::from_slice(
            &axum::body::to_bytes(r_bundle.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(summary.artifact_type, ArtifactType::ReleaseBundle);

        let r_job = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dev-1/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "bundle-1.0.0-stable",
                            "idempotencyKey": "idem-bundle-1"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_job.status(), StatusCode::ACCEPTED);
        let job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_job.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let decoded = job.manifest.decode(&key.verifying_key()).unwrap();
        assert_eq!(decoded.bundle_items.len(), 2);
        assert!(decoded.bundle_items[0].artifact_url.contains("rel-bs-1"));
        assert!(decoded.bundle_items[1].artifact_url.contains("rel-voice-1"));
    }

    #[tokio::test]
    async fn create_bundle_release_supports_policy_packages_topological_order_requires_and_min_app_version()
     {
        let dir = TestDir::new();
        let (config, key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            base_template_manifest("rel-bs-2", 0, 0),
            "firmware/stable/rel-bs-2/brainstem.tar.gz",
            "rel-bs-2",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let mut voice_m = base_template_manifest("rel-voice-2", 0, 0);
        voice_m["artifactType"] = serde_json::json!("component_release");
        voice_m["component"] = serde_json::json!("voice");
        voice_m["version"] = serde_json::json!("0.6.0");
        voice_m["sequence"] = serde_json::json!(12);
        voice_m["minAppVersion"] = serde_json::json!("0.0.9");
        voice_m["requires"] = serde_json::json!({ "brainstem": "1.2.0" });
        let r_voice = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "manifest": voice_m,
                            "objectKey": "components/voice/stable/rel-voice-2/voice.tar.gz"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_voice.status(), StatusCode::CREATED);

        let mut pol_m = base_template_manifest("rel-pol-flat-1", 0, 0);
        pol_m["artifactType"] = serde_json::json!("policy_package");
        pol_m["policySlot"] = serde_json::json!("flat");
        pol_m["shadowFrames"] = serde_json::json!(40);
        pol_m["activate"] = serde_json::json!(true);
        pol_m["version"] = serde_json::json!("1.1.0");
        pol_m["sequence"] = serde_json::json!(13);
        pol_m["minAppVersion"] = serde_json::json!("0.0.8");
        pol_m["requires"] = serde_json::json!({ "brainstem": "1.2.0" });
        let r_pol = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "manifest": pol_m,
                            "objectKey": "policies/flat/stable/rel-pol-flat-1/policy.tar.gz"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pol.status(), StatusCode::CREATED);

        // Pass sources in deliberately reverse order (policy -> voice -> brainstem) to verify auto-sorting.
        let r_bundle = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases/bundle")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "bundle-2.0.0-stable",
                            "version": "2.0.0",
                            "sequence": 40,
                            "channel": "stable",
                            "sourceReleaseIds": ["rel-pol-flat-1", "rel-voice-2", "rel-bs-2"],
                            "requires": { "brainstem": "0.0.1" },
                            "changelog": "整机原子升级含平地策略"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bundle.status(), StatusCode::CREATED);
        let summary: ReleaseSummary = serde_json::from_slice(
            &axum::body::to_bytes(r_bundle.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(summary.artifact_type, ArtifactType::ReleaseBundle);
        assert_eq!(summary.min_app_version.as_deref(), Some("0.0.9"));
        assert_eq!(
            summary.requires.get("brainstem").map(String::as_str),
            Some("0.0.1")
        );
        assert!(summary.artifact_size_bytes > 0);
        assert_eq!(summary.bundle_items.len(), 3);
        assert_eq!(summary.bundle_items[0].component, "brainstem");
        assert_eq!(summary.bundle_items[1].component, "voice");
        assert_eq!(summary.bundle_items[2].component, "policy-flat");
        assert_eq!(summary.bundle_items[2].policy_slot.as_deref(), Some("flat"));

        // Verify /v1/public/firmware/latest returns the signed ReleaseBundle with all 3 artifacts.
        let r_pub = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/latest?model=THUNDER+01&hardware_revision=rdk-s100p")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pub.status(), StatusCode::OK);
        let pub_body: PublicFirmwareLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_pub.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pub_body.release.release_id, "bundle-2.0.0-stable");
        assert_eq!(pub_body.release.min_app_version.as_deref(), Some("0.0.9"));
        assert_eq!(pub_body.artifacts.len(), 3);
        assert_eq!(
            pub_body.artifacts[2].component.as_deref(),
            Some("policy-flat")
        );
        assert_eq!(pub_body.artifacts[2].policy_slot.as_deref(), Some("flat"));
        let decoded = pub_body.manifest.decode(&key.verifying_key()).unwrap();
        assert_eq!(decoded.min_app_version.as_deref(), Some("0.0.9"));
        assert_eq!(decoded.bundle_items.len(), 3);
        assert_eq!(decoded.bundle_items[2].policy_slot.as_deref(), Some("flat"));
        assert_eq!(decoded.bundle_items[2].effective_shadow_frames(), 40);
    }

    #[tokio::test]
    async fn android_apk_download_accel_proxy_supports_get_head_and_rejects_mismatch() {
        let dir = TestDir::new();
        let (mut config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({}),
            base_template_manifest("rel-unused", 0, 0),
            "firmware/qa/rel-unused/a.tar.gz",
            "rel-unused",
        );
        config.app_download_base_url = Some("https://api.dosorobotics.com/ota".into());
        config.app_download_accel_prefix = Some("/_internal_oss_apk".into());
        let get_q = oss_signed_query(
            &config,
            "GET",
            "apps/android/qa/0.0.1/doso-0.0.1-vc1.apk",
            1_700_000_000,
        )
        .unwrap();
        let head_q = oss_signed_query(
            &config,
            "HEAD",
            "apps/android/qa/0.0.1/doso-0.0.1-vc1.apk",
            1_700_000_000,
        )
        .unwrap();
        assert_ne!(get_q, head_q);

        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let publish = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/apps/android/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "channel": "qa",
                            "versionName": "0.0.1",
                            "versionCode": 1,
                            "minSupportedCode": 1,
                            "changelog": "test",
                            "apkSha256": "a".repeat(64),
                            "apkSizeBytes": 1234,
                            "objectKey": "apps/android/qa/0.0.1/doso-0.0.1-vc1.apk"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(publish.status(), StatusCode::OK);

        let latest = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/latest?channel=qa&version_code=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(latest.status(), StatusCode::OK);
        let latest_body: AndroidAppLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(latest.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            latest_body.download_url,
            "https://api.dosorobotics.com/ota/v1/apps/android/download?channel=qa&version_code=1"
        );

        let get_dl = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/download?channel=qa&version_code=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_dl.status(), StatusCode::OK);
        let get_accel = get_dl
            .headers()
            .get("x-accel-redirect")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            get_accel.starts_with("/_internal_oss_apk/apps/android/qa/0.0.1/doso-0.0.1-vc1.apk?")
        );
        assert!(get_accel.contains("OSSAccessKeyId="));
        assert_eq!(
            get_dl.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/vnd.android.package-archive"
        );
        assert_eq!(
            get_dl.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"doso-0.0.1-vc1.apk\""
        );

        let head_dl = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/v1/apps/android/download?channel=qa&version_code=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head_dl.status(), StatusCode::OK);
        let head_accel = head_dl
            .headers()
            .get("x-accel-redirect")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            head_accel.starts_with("/_internal_oss_apk/apps/android/qa/0.0.1/doso-0.0.1-vc1.apk?")
        );
        assert_ne!(head_accel, get_accel);

        let mismatch = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/download?channel=qa&version_code=999")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mismatch.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_jobs_returns_persisted_jobs_sorted_and_filtered() {
        let dir = TestDir::new();
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dog-01": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary" }
            }),
            base_template_manifest("rel-1", 0, 0),
            "firmware/qa/rel-1/brainstem.tar.gz",
            "rel-1",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        // Unauthenticated request must be rejected.
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/jobs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Start a job on dog-01 and verify it appears in both /v1/jobs and /v1/devices/{id}/firmware/jobs.
        let start = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dog-01/firmware/jobs")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"releaseId": "rel-1", "idempotencyKey": "list-test-1"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::ACCEPTED);
        let started: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(start.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        let job_id = started["jobId"].as_str().unwrap().to_string();

        let all = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/jobs?limit=10")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(all.status(), StatusCode::OK);
        let list: Vec<serde_json::Value> =
            serde_json::from_slice(&axum::body::to_bytes(all.into_body(), 65536).await.unwrap())
                .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["jobId"], job_id);
        assert!(list[0].get("manifest").is_none());

        let per_dev = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/dog-01/firmware/jobs")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(per_dev.status(), StatusCode::OK);
        let dev_list: Vec<serde_json::Value> = serde_json::from_slice(
            &axum::body::to_bytes(per_dev.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dev_list.len(), 1);
        assert_eq!(dev_list[0]["deviceId"], "dog-01");
    }

    #[tokio::test]
    async fn universal_arm64_release_matches_multiple_boards_and_rewrites_manifest_before_signing()
    {
        let dir = TestDir::new();
        let token = "test-bearer-token-1234567890";
        let (mut cfg, signing_key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dog-rdk": {
                    "model": "THUNDER 01",
                    "hardwareRevision": "rdk-s100p",
                    "enabled": true,
                    "ring": "canary",
                    "tags": ["dog3"]
                },
                "dog-nx": {
                    "model": "THUNDER 01",
                    "hardwareRevision": "jetson-xavier-nx",
                    "enabled": true,
                    "ring": "canary",
                    "tags": ["dog4"]
                }
            }),
            serde_json::json!({
                "manifestVersion": 1,
                "releaseId": "brainstem-0.0.6-qa",
                "channel": "qa",
                "sequence": 210,
                "version": "0.0.6-qa.1",
                "issuedAtMs": 0,
                "expiresAtMs": 1800000,
                "model": "THUNDER 01",
                "hardwareRevision": "arm64-universal",
                "minimumBootloaderVersion": "1.0.0",
                "minimumBrainstemVersion": "0.0.1",
                "minimumBatteryPercent": 20,
                "artifactUrl": "https://placeholder.invalid/signed",
                "artifactSizeBytes": 4096,
                "artifactSha256": "a".repeat(64),
                "keyId": "release-key-2026-01",
                "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 30000 },
                "artifactType": "brainstem_release"
            }),
            "firmware/qa/brainstem-0.0.6-qa/brainstem.tar.gz",
            "brainstem-0.0.6-qa",
        );
        cfg.rollout_auto_dispatch = true;
        let verifying_key = signing_key.verifying_key();
        let app = build_router(cfg).unwrap();

        for dev in ["dog-rdk", "dog-nx"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/v1/devices/{dev}/firmware/releases"))
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let rels: Vec<serde_json::Value> = serde_json::from_slice(
                &axum::body::to_bytes(resp.into_body(), 65536).await.unwrap(),
            )
            .unwrap();
            assert_eq!(rels.len(), 1);
            assert_eq!(rels[0]["releaseId"], "brainstem-0.0.6-qa");
        }

        let ro_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "rolloutId": "ro-universal-1",
                            "releaseId": "brainstem-0.0.6-qa",
                            "targetModel": "THUNDER 01",
                            "stages": [{ "name": "canary", "ring": "canary", "percent": 100 }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ro_resp.status(), StatusCode::CREATED);

        for (dev, expected_hw) in [("dog-rdk", "rdk-s100p"), ("dog-nx", "jetson-xavier-nx")] {
            let next = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/v1/agent/devices/{dev}/next-job"))
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(next.status(), StatusCode::OK);
            let body: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(next.into_body(), 65536).await.unwrap(),
            )
            .unwrap();
            let env: doso_ota::ManifestEnvelope =
                serde_json::from_value(body["manifest"].clone()).unwrap();
            let manifest = env.decode(&verifying_key).unwrap();
            assert_eq!(manifest.hardware_revision, expected_hw);
        }
    }

    #[tokio::test]
    async fn public_firmware_catalog_filters_stable_non_admin_and_signs_offline_manifest() {
        let dir = TestDir::new();
        let (mut cfg, signing_key) = write_test_env(
            dir.path(),
            serde_json::json!({}),
            serde_json::json!({
                "manifestVersion": 1,
                "releaseId": "brainstem-1.0.0-qa",
                "channel": "qa",
                "sequence": 999,
                "version": "1.0.0-qa.1",
                "issuedAtMs": 0,
                "expiresAtMs": 1800000,
                "model": "THUNDER 01",
                "hardwareRevision": "rdk-s100p",
                "minimumBootloaderVersion": "1.0.0",
                "minimumBrainstemVersion": "0.0.1",
                "minimumBatteryPercent": 20,
                "artifactUrl": "https://placeholder.invalid/qa",
                "artifactSizeBytes": 2048,
                "artifactSha256": "a".repeat(64),
                "keyId": "release-key-2026-01",
                "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 30000 },
                "artifactType": "brainstem_release"
            }),
            "firmware/qa/brainstem-1.0.0-qa/brainstem.tar.gz",
            "brainstem-1.0.0-qa",
        );
        cfg.app_download_base_url = Some("https://api.dosorobotics.com/ota".into());

        // Write an admin-only `stable` hardware firmware (must be hidden from public endpoints!).
        let hw_dir = dir.path().join("releases").join("fw-esp32-2.0.0");
        fs::create_dir_all(&hw_dir).unwrap();
        fs::write(
            hw_dir.join("manifest.template.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "manifest": {
                    "manifestVersion": 1,
                    "releaseId": "fw-esp32-2.0.0",
                    "channel": "stable",
                    "sequence": 500,
                    "version": "2.0.0",
                    "issuedAtMs": 0,
                    "expiresAtMs": 1800000,
                    "model": "THUNDER 01",
                    "hardwareRevision": "rdk-s100p",
                    "minimumBootloaderVersion": "1.0.0",
                    "minimumBrainstemVersion": "0.0.1",
                    "minimumBatteryPercent": 20,
                    "artifactUrl": "https://placeholder.invalid/esp32",
                    "artifactSizeBytes": 1024,
                    "artifactSha256": "b".repeat(64),
                    "keyId": "release-key-2026-01",
                    "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 30000 },
                    "artifactType": "component_release",
                    "component": "fw-esp32"
                },
                "objectKey": "firmware/stable/fw-esp32-2.0.0/fw.tar.gz"
            }))
            .unwrap(),
        )
        .unwrap();

        // Write a universal `stable` brainstem release (eligible for login-free public OTA!).
        let stable_dir = dir.path().join("releases").join("brainstem-1.2.0-stable");
        fs::create_dir_all(&stable_dir).unwrap();
        fs::write(
            stable_dir.join("manifest.template.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "manifest": {
                    "manifestVersion": 1,
                    "releaseId": "brainstem-1.2.0-stable",
                    "channel": "stable",
                    "sequence": 120,
                    "version": "1.2.0",
                    "issuedAtMs": 0,
                    "expiresAtMs": 1800000,
                    "model": "THUNDER 01",
                    "hardwareRevision": "arm64-universal",
                    "minimumBootloaderVersion": "1.0.0",
                    "minimumBrainstemVersion": "0.0.1",
                    "minimumBatteryPercent": 20,
                    "artifactUrl": "https://placeholder.invalid/stable",
                    "artifactSizeBytes": 8192,
                    "artifactSha256": "c".repeat(64),
                    "keyId": "release-key-2026-01",
                    "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 30000 },
                    "artifactType": "brainstem_release"
                },
                "objectKey": "firmware/stable/brainstem-1.2.0/brainstem.tar.gz",
                "changelog": "优化平地步态稳定性，新增机身升降模式",
                "publishedAtMs": 1795800000000i64
            }))
            .unwrap(),
        )
        .unwrap();

        // Write bootstrap agent metadata so public /latest & /bootstrap-agent routes are also covered.
        fs::create_dir_all(dir.path().join("bootstrap")).unwrap();
        fs::write(
            dir.path().join("bootstrap").join("ota-agent.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": "0.1.0",
                "arch": "aarch64",
                "sizeBytes": 6350328,
                "sha256": "d".repeat(64),
                "objectKey": "firmware/bootstrap/doso-ota-0.1.0-linux-arm64"
            }))
            .unwrap(),
        )
        .unwrap();

        let app = build_router(cfg).unwrap();

        // 1. Unauthenticated GET /v1/public/firmware/latest returns ONLY the stable non-admin release.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(
                        "/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let parsed: PublicFirmwareLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(parsed.release.release_id, "brainstem-1.2.0-stable");
        assert_eq!(
            parsed.release.changelog.as_deref(),
            Some("优化平地步态稳定性，新增机身升降模式")
        );
        assert_eq!(parsed.release.published_at_ms, Some(1795800000000));
        assert_eq!(parsed.available_releases.len(), 1);
        assert_eq!(
            parsed.download_url.as_deref(),
            Some(
                "https://api.dosorobotics.com/ota/v1/public/firmware/download?release_id=brainstem-1.2.0-stable"
            )
        );
        let decoded = parsed
            .manifest
            .decode(&signing_key.verifying_key())
            .unwrap();
        assert_eq!(decoded.channel, "stable");
        assert_eq!(decoded.hardware_revision, "rdk-s100p");
        assert!(decoded.expires_at_ms - now_ms() >= 6 * 24 * 3600 * 1000);

        // 2. Requesting qa or fw-esp32 explicitly via latest or download returns 404 (never leaked).
        for blocked in ["brainstem-1.0.0-qa", "fw-esp32-2.0.0"] {
            let r_latest = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!(
                            "/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p&release_id={blocked}"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_latest.status(), StatusCode::NOT_FOUND, "latest {blocked}");

            let r_dl = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/v1/public/firmware/download?release_id={blocked}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_dl.status(), StatusCode::NOT_FOUND, "download {blocked}");
        }

        // 3. Public download for the eligible stable release redirects to signed OSS URL without leaking secret.
        let r_dl_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/download?release_id=brainstem-1.2.0-stable")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dl_ok.status(), StatusCode::TEMPORARY_REDIRECT);
        let loc = r_dl_ok
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(loc.starts_with(
            "https://doso-ota-prod-shanghai.oss-cn-shanghai.aliyuncs.com/firmware/stable/brainstem-1.2.0/brainstem.tar.gz?"
        ));
        assert!(!loc.contains("sk-secret-value"));

        // 4. Bootstrap agent metadata & public download route.
        let ba = parsed
            .bootstrap_agent
            .as_ref()
            .expect("bootstrap_agent present");
        assert_eq!(ba.version, "0.1.0");
        assert_eq!(ba.arch, "aarch64");
        assert_eq!(ba.size_bytes, 6350328);
        assert_eq!(
            ba.download_url,
            "https://api.dosorobotics.com/ota/v1/public/firmware/bootstrap-agent"
        );
        assert!(ba.verify_key_pem.contains("-----BEGIN PUBLIC KEY-----"));

        let r_ba_dl = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/bootstrap-agent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ba_dl.status(), StatusCode::TEMPORARY_REDIRECT);
        let ba_loc = r_ba_dl
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ba_loc.starts_with(
            "https://doso-ota-prod-shanghai.oss-cn-shanghai.aliyuncs.com/firmware/bootstrap/doso-ota-0.1.0-linux-arm64?"
        ));
        assert!(!ba_loc.contains("sk-secret-value"));
    }

    #[tokio::test]
    async fn remote_command_queue_roundtrip_and_auth_enforcement() {
        let dir = TestDir::new();
        let (cfg, _) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dog-remote-1": {
                    "model": "THUNDER 01",
                    "hardwareRevision": "rdk-s100p",
                    "enabled": true,
                    "ring": "prod",
                    "tags": ["customer"]
                }
            }),
            serde_json::json!({
                "manifestVersion": 1,
                "releaseId": "rel-dummy-1",
                "channel": "stable",
                "sequence": 1,
                "version": "1.0.0",
                "issuedAtMs": 0,
                "expiresAtMs": 1800000,
                "model": "THUNDER 01",
                "hardwareRevision": "rdk-s100p",
                "minimumBootloaderVersion": "1.0.0",
                "minimumBrainstemVersion": "0.0.1",
                "minimumBatteryPercent": 20,
                "artifactUrl": "https://placeholder.invalid/rel",
                "artifactSizeBytes": 1024,
                "artifactSha256": "a".repeat(64),
                "keyId": "release-key-2026-01",
                "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 30000 },
                "artifactType": "brainstem_release"
            }),
            "firmware/stable/rel-dummy-1/brainstem.tar.gz",
            "rel-dummy-1",
        );
        let token = cfg.verify_api_token.clone();
        let app = build_router(cfg).unwrap();

        // 1. Unauthenticated access rejected with 401.
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/dog-remote-1/commands")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Enqueue an ops_tunnel_ensure command -> 202 Accepted.
        let r_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dog-remote-1/commands")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "kind": "ops_tunnel_ensure",
                            "ttlSeconds": 300
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_create.status(), StatusCode::ACCEPTED);
        let created: RemoteCommand = serde_json::from_slice(
            &axum::body::to_bytes(r_create.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(created.status, RemoteCommandStatus::Pending);
        assert_eq!(created.unit.as_deref(), Some("doso-ops-tunnel.service"));

        // 3. Agent polls next-command -> transitions to Dispatched.
        let r_next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/dog-remote-1/next-command")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_next.status(), StatusCode::OK);
        let polled: RemoteCommand = serde_json::from_slice(
            &axum::body::to_bytes(r_next.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(polled.command_id, created.command_id);
        assert_eq!(polled.status, RemoteCommandStatus::Dispatched);

        // 4. Agent reports Succeeded with output -> persisted & next poll returns 204.
        let r_rep = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/dog-remote-1/commands/{}/report",
                        created.command_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "status": "succeeded",
                            "output": "restarted doso-ops-tunnel.service"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rep.status(), StatusCode::OK);

        let r_empty = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/dog-remote-1/next-command")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_empty.status(), StatusCode::NO_CONTENT);

        // 5. Reject non-allowlisted unit (e.g. sshd.service).
        let r_bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dog-remote-1/commands")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "kind": "restart_service",
                            "unit": "sshd.service"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bad.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn releases_endpoint_exposes_object_keys_while_public_firmware_latest_never_does() {
        let dir = TestDir::new();
        let mut stable_bs = base_template_manifest("rel-bs-stable", 0, 0);
        stable_bs["channel"] = serde_json::json!("stable");
        stable_bs["sequence"] = serde_json::json!(10);
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            stable_bs,
            "firmware/stable/rel-bs-stable/brainstem.tar.gz",
            "rel-bs-stable",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let mut voice_m = base_template_manifest("rel-voice-stable", 0, 0);
        voice_m["channel"] = serde_json::json!("stable");
        voice_m["artifactType"] = serde_json::json!("component_release");
        voice_m["component"] = serde_json::json!("voice");
        voice_m["version"] = serde_json::json!("0.7.0");
        voice_m["sequence"] = serde_json::json!(11);
        let r_voice = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "manifest": voice_m,
                            "objectKey": "components/voice/stable/rel-voice-stable/voice.tar.gz"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_voice.status(), StatusCode::CREATED);

        let r_bundle = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases/bundle")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "bundle-stable-p01",
                            "version": "2.1.0",
                            "sequence": 20,
                            "channel": "stable",
                            "sourceReleaseIds": ["rel-bs-stable", "rel-voice-stable"]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bundle.status(), StatusCode::CREATED);

        // Authenticated GET /v1/releases populates objectKey & bundleObjectKeys.
        let r_all = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_all.status(), StatusCode::OK);
        let all_json: Vec<serde_json::Value> = serde_json::from_slice(
            &axum::body::to_bytes(r_all.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let bs_entry = all_json
            .iter()
            .find(|r| r["releaseId"] == "rel-bs-stable")
            .unwrap();
        assert_eq!(
            bs_entry["objectKey"],
            "firmware/stable/rel-bs-stable/brainstem.tar.gz"
        );
        assert!(bs_entry.get("bundleObjectKeys").is_none());

        let bundle_entry = all_json
            .iter()
            .find(|r| r["releaseId"] == "bundle-stable-p01")
            .unwrap();
        assert!(bundle_entry.get("objectKey").is_none());
        let bundle_keys: Vec<&str> = bundle_entry["bundleObjectKeys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            bundle_keys,
            vec![
                "components/voice/stable/rel-voice-stable/voice.tar.gz",
                "firmware/stable/rel-bs-stable/brainstem.tar.gz",
            ]
        );

        // Device-scoped releases route does NOT expose internal object keys.
        let r_dev = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/dev-1/firmware/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dev.status(), StatusCode::OK);
        let dev_text = String::from_utf8(
            axum::body::to_bytes(r_dev.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!dev_text.contains("objectKey"));
        assert!(!dev_text.contains("bundleObjectKeys"));

        // CRITICAL: Unauthenticated GET /v1/public/firmware/latest NEVER exposes objectKey or bundleObjectKeys.
        let r_pub = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/latest?model=THUNDER+01&hardware_revision=rdk-s100p")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pub.status(), StatusCode::OK);
        let pub_bytes = axum::body::to_bytes(r_pub.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let pub_text = String::from_utf8(pub_bytes.to_vec()).unwrap();
        assert!(!pub_text.contains("\"objectKey\""));
        assert!(!pub_text.contains("\"bundleObjectKeys\""));
        let pub_json: serde_json::Value = serde_json::from_slice(&pub_bytes).unwrap();
        assert!(pub_json["release"].get("objectKey").is_none());
        assert!(pub_json["release"].get("bundleObjectKeys").is_none());
        for rel in pub_json["availableReleases"].as_array().unwrap() {
            assert!(rel.get("objectKey").is_none());
            assert!(rel.get("bundleObjectKeys").is_none());
        }
    }

    #[tokio::test]
    async fn android_app_releases_admin_endpoint_scans_all_channels_and_requires_auth() {
        let dir = TestDir::new();
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({}),
            base_template_manifest("rel-1", 0, 0),
            "firmware/qa/rel-1/brainstem.tar.gz",
            "rel-1",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        // 1. Unauthenticated GET /v1/apps/android/releases -> 401.
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/releases")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Empty directory -> 200 OK { "releases": [] }.
        let r_empty = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_empty.status(), StatusCode::OK);
        let empty_body: AndroidAppReleasesResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_empty.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(empty_body.releases.is_empty());

        // 3. Publish prod + qa releases, plus a historical manifest and a corrupt file.
        for (ch, ver_name, ver_code, key, sha) in [
            (
                "prod",
                "1.2.0",
                120u64,
                "apps/android/prod/1.2.0/doso-1.2.0-vc120.apk",
                "1".repeat(64),
            ),
            (
                "qa",
                "1.3.0-qa",
                130u64,
                "apps/android/qa/1.3.0-qa/doso-1.3.0-vc130.apk",
                "2".repeat(64),
            ),
        ] {
            let r_pub = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/apps/android/releases")
                        .header("authorization", format!("Bearer {token}"))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&serde_json::json!({
                                "channel": ch,
                                "versionName": ver_name,
                                "versionCode": ver_code,
                                "apkSha256": sha,
                                "apkSizeBytes": 20_000_000,
                                "objectKey": key
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_pub.status(), StatusCode::OK);
        }

        // Write an additional historical prod manifest and a malformed file.
        let prod_dir = dir.path().join("apps").join("android").join("prod");
        fs::write(
            prod_dir.join("vc110.json"),
            serde_json::to_vec(&serde_json::json!({
                "channel": "prod",
                "versionName": "1.1.0",
                "versionCode": 110,
                "apkSha256": "3".repeat(64),
                "apkSizeBytes": 19_000_000,
                "objectKey": "apps/android/prod/1.1.0/doso-1.1.0-vc110.apk",
                "publishedAtMs": 1_700_000_000_000i64
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(prod_dir.join("corrupt.json"), b"{not-json").unwrap();

        let r_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_list.status(), StatusCode::OK);
        let list_val: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_list.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let arr = list_val["releases"].as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["channel"], "prod");
        assert_eq!(arr[0]["versionName"], "1.2.0");
        assert_eq!(arr[0]["versionCode"], 120);
        assert_eq!(
            arr[0]["objectKey"],
            "apps/android/prod/1.2.0/doso-1.2.0-vc120.apk"
        );
        assert_eq!(arr[0]["sha256"], "1".repeat(64));
        assert!(arr[0]["publishedAtMs"].as_i64().unwrap() > 0);
        assert_eq!(arr[1]["channel"], "prod");
        assert_eq!(arr[1]["versionCode"], 110);
        assert_eq!(arr[2]["channel"], "qa");
        assert_eq!(arr[2]["versionCode"], 130);

        // Existing GET /v1/apps/android/latest still works unchanged.
        let r_latest = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/apps/android/latest?channel=prod&version_code=100")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_latest.status(), StatusCode::OK);
        let latest: AndroidAppLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_latest.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(latest.version_code, 120);
        assert!(latest.update_available);
    }

    #[test]
    fn parse_rollout_auto_dispatch_defaults_false_and_accepts_only_explicit_truthy_values() {
        for raw in [
            None,
            Some(""),
            Some(" "),
            Some("0"),
            Some("false"),
            Some("FALSE"),
            Some("no"),
            Some("True"),
            Some("YES"),
            Some("2"),
        ] {
            assert!(
                !parse_rollout_auto_dispatch(raw),
                "expected false for {raw:?}"
            );
        }
        for raw in [
            Some("1"),
            Some("true"),
            Some("TRUE"),
            Some("yes"),
            Some(" true "),
        ] {
            assert!(
                parse_rollout_auto_dispatch(raw),
                "expected true for {raw:?}"
            );
        }
    }

    #[tokio::test]
    async fn rollout_auto_dispatch_disabled_by_default_blocks_rollout_jobs_but_allows_manual_push()
    {
        let dir = TestDir::new();
        let devices = serde_json::json!({
            "canary-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary" },
            "manual-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "prod" }
        });
        let (config, _key) = write_test_env(
            dir.path(),
            devices,
            base_template_manifest("rel-killswitch", 0, 0),
            "firmware/qa/rel-killswitch/brainstem.tar.gz",
            "rel-killswitch",
        );
        assert!(!config.rollout_auto_dispatch);
        let token = config.verify_api_token.clone();
        let app = build_router(config.clone()).unwrap();

        // /health exposes rolloutAutoDispatch=false.
        let r_health = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_health.status(), StatusCode::OK);
        let health_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_health.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(health_json["rolloutAutoDispatch"], false);

        // Creating a rollout when disabled starts in paused_manual.
        let r_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "rolloutId": "ro-paused-default",
                            "releaseId": "rel-killswitch",
                            "stages": [{ "name": "canary", "ring": "canary", "percent": 100 }]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_create.status(), StatusCode::CREATED);
        let created: RolloutView = serde_json::from_slice(
            &axum::body::to_bytes(r_create.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(created.campaign.status, RolloutStatus::PausedManual);

        // GET /v1/rollouts preserves array body and sets X-Rollout-Auto-Dispatch header.
        let r_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/rollouts")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_list.status(), StatusCode::OK);
        assert_eq!(
            r_list.headers().get("x-rollout-auto-dispatch").unwrap(),
            "false"
        );

        // Even if the rollout is resumed to Active, agent_next_job MUST NOT dispatch rollout jobs.
        let r_resume = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts/ro-paused-default/resume")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_resume.status(), StatusCode::OK);

        let r_next_blocked = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/canary-1/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_next_blocked.status(), StatusCode::NO_CONTENT);

        // Explicit single-device manual job STILL dispatches normally.
        let r_manual = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/manual-1/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"releaseId":"rel-killswitch","idempotencyKey":"idem-manual-1"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_manual.status(), StatusCode::ACCEPTED);
        let manual_job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_manual.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        let r_manual_next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/manual-1/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_manual_next.status(), StatusCode::OK);
        let polled_manual: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_manual_next.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(polled_manual.job_id, manual_job.job_id);
        assert!(polled_manual.rollout_id.is_none());

        // When enabled on reload, /health and /v1/rollouts reflect true and rollout job dispatches,
        // and if disabled again while that rollout job is still scheduled, next-job blocks it too.
        let mut enabled_cfg = config.clone();
        enabled_cfg.rollout_auto_dispatch = true;
        let app_enabled = build_router(enabled_cfg).unwrap();
        let r_health_on = app_enabled
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let health_on: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_health_on.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(health_on["rolloutAutoDispatch"], true);

        let r_rollout_job = app_enabled
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/canary-1/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rollout_job.status(), StatusCode::OK);

        // Reload with rollout_auto_dispatch=false: existing scheduled rollout job is NOT dispatched.
        let app_disabled_again = build_router(config).unwrap();
        let r_existing_ro_blocked = app_disabled_again
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/canary-1/next-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_existing_ro_blocked.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn agent_job_status_sync_refresh_verifying_cancel_409_cloud_phase_and_ttl_clamp() {
        let dir = TestDir::new();
        // Template TTL (24h) is much longer than signed_url_ttl_seconds (600s) -> must be clamped.
        let long_ttl_manifest = base_template_manifest("rel-p04", 1_000, 1_000 + 86_400_000);
        let (mut config, key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true },
                "dev-2": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            long_ttl_manifest,
            "firmware/qa/rel-p04/brainstem.tar.gz",
            "rel-p04",
        );
        config.signed_url_ttl_seconds = 600;
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let before_ms = now_ms();
        let r_start = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dev-1/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"releaseId":"rel-p04","idempotencyKey":"idem-p04-1"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let after_ms = now_ms();
        assert_eq!(r_start.status(), StatusCode::ACCEPTED);
        let job1: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_start.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let m1 = job1.manifest.decode(&key.verifying_key()).unwrap();
        assert!(
            m1.expires_at_ms >= before_ms + 600_000 && m1.expires_at_ms <= after_ms + 600_000,
            "manifest expires_at_ms={} must be clamped to signed_url_ttl_ms (600_000)",
            m1.expires_at_ms
        );

        // Unauthenticated agent job status -> 401.
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/v1/agent/devices/dev-1/jobs/{}", job1.job_id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // Wrong device or nonexistent job -> 404.
        let r_wrong_dev = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/v1/agent/devices/dev-2/jobs/{}", job1.job_id))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_wrong_dev.status(), StatusCode::NOT_FOUND);

        let r_missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/dev-1/jobs/nonexistent-job")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_missing.status(), StatusCode::NOT_FOUND);

        // Without ?refresh=1 -> returns status without manifest.
        let r_status = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/v1/agent/devices/dev-1/jobs/{}", job1.job_id))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_status.status(), StatusCode::OK);
        let status_val: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_status.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(status_val["jobId"], job1.job_id);
        assert_eq!(status_val["deviceId"], "dev-1");
        assert_eq!(status_val["phase"], "scheduled");
        assert_eq!(status_val["terminal"], false);
        assert!(status_val.get("manifest").is_none());

        // Move job1 to "verifying" and request ?refresh=1 -> returns freshly signed manifest.
        let r_verifying = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/dev-1/jobs/{}/report",
                        job1.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"phase":"verifying"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_verifying.status(), StatusCode::OK);

        let refresh_before = now_ms();
        let r_refreshed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/v1/agent/devices/dev-1/jobs/{}?refresh=1",
                        job1.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let refresh_after = now_ms();
        assert_eq!(r_refreshed.status(), StatusCode::OK);
        let refreshed: AgentJobStatusResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_refreshed.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(refreshed.phase, "verifying");
        assert!(!refreshed.terminal);
        let env = refreshed.manifest.expect("manifest present on refresh=1");
        let decoded = env.decode(&key.verifying_key()).unwrap();
        assert_eq!(decoded.release_id, "rel-p04");
        assert!(decoded.artifact_url.contains("Expires="));
        assert!(
            decoded.expires_at_ms >= refresh_before + 600_000
                && decoded.expires_at_ms <= refresh_after + 600_000
        );

        // Cancel while in "verifying" -> 200 OK, phase="cancelled".
        let r_cancel = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/devices/dev-1/firmware/jobs/{}/cancel",
                        job1.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_cancel.status(), StatusCode::OK);
        let cancelled: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_cancel.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cancelled.phase, "cancelled");

        // ?refresh=1 on terminal job omits manifest and returns terminal=true.
        let r_term = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/v1/agent/devices/dev-1/jobs/{}?refresh=1",
                        job1.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_term.status(), StatusCode::OK);
        let term_val: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_term.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(term_val["phase"], "cancelled");
        assert_eq!(term_val["terminal"], true);
        assert!(term_val.get("manifest").is_none());

        // Reporting a non-matching phase to terminal job returns 409 with error.cloudPhase.
        let r_conflict = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/dev-1/jobs/{}/report",
                        job1.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"phase":"waiting_safe_window"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_conflict.status(), StatusCode::CONFLICT);
        let err_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_conflict.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(err_json["error"]["code"], "job_already_terminal");
        assert_eq!(err_json["error"]["cloudPhase"], "cancelled");
        assert!(
            err_json["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty())
        );

        // Start job2 and move to post-switch phase "installing": ?refresh=1 MUST NOT include manifest,
        // and cancel MUST reject with 409.
        let r_start2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dev-1/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"releaseId":"rel-p04","idempotencyKey":"idem-p04-2"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_start2.status(), StatusCode::ACCEPTED);
        let job2: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_start2.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        let r_inst = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/dev-1/jobs/{}/report",
                        job2.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"phase":"installing"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_inst.status(), StatusCode::OK);

        let r_post_switch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/v1/agent/devices/dev-1/jobs/{}?refresh=1",
                        job2.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_post_switch.status(), StatusCode::OK);
        let post_val: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_post_switch.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(post_val["phase"], "installing");
        assert_eq!(post_val["terminal"], false);
        assert!(post_val.get("manifest").is_none());

        let r_cancel_inst = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/devices/dev-1/firmware/jobs/{}/cancel",
                        job2.job_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_cancel_inst.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn clear_recovery_remote_command_http_roundtrip() {
        let dir = TestDir::new();
        let (cfg, _) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dog-rec-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            base_template_manifest("rel-rec-1", 0, 0),
            "firmware/stable/rel-rec-1/brainstem.tar.gz",
            "rel-rec-1",
        );
        let token = cfg.verify_api_token.clone();
        let app = build_router(cfg).unwrap();

        let r_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dog-rec-1/commands")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"kind":"clear_recovery","ttlSeconds":120}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_create.status(), StatusCode::ACCEPTED);
        let created: RemoteCommand = serde_json::from_slice(
            &axum::body::to_bytes(r_create.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(created.kind, RemoteCommandKind::ClearRecovery);
        assert!(created.unit.is_none());
        assert!(created.component.is_none());

        let r_next = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/dog-rec-1/next-command")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_next.status(), StatusCode::OK);
        let next_val: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_next.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(next_val["kind"], "clear_recovery");
        assert_eq!(next_val["status"], "dispatched");

        let r_rep = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/v1/agent/devices/dog-rec-1/commands/{}/report",
                        created.command_id
                    ))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"status":"succeeded","output":"recovery cleared"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rep.status(), StatusCode::OK);
        let done: RemoteCommand = serde_json::from_slice(
            &axum::body::to_bytes(r_rep.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(done.status, RemoteCommandStatus::Succeeded);
        assert_eq!(done.output.as_deref(), Some("recovery cleared"));
    }

    #[tokio::test]
    async fn enriched_device_status_report_and_legacy_backward_compat() {
        let dir = TestDir::new();
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dog-legacy": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true },
                "dog-p06": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            base_template_manifest("rel-p06", 0, 0),
            "firmware/qa/rel-p06/brainstem.tar.gz",
            "rel-p06",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        // 1. Legacy agent omits agentVersion/agentGitSha/safety/localJob -> 200 OK, fields omitted.
        let r_legacy = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/agent/devices/dog-legacy/status")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "bootId": "boot-old",
                            "firmwareVersion": "0.0.5",
                            "brainstemReady": true,
                            "strategyReady": true,
                            "canReadOnly": false
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_legacy.status(), StatusCode::OK);
        let legacy_val: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_legacy.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(legacy_val.get("agentVersion").is_none());
        assert!(legacy_val.get("agentGitSha").is_none());
        assert!(legacy_val.get("safety").is_none());
        assert!(legacy_val.get("localJob").is_none());

        // 2. Enriched agent POST with safety + agentVersion + agentGitSha + localJob.
        let r_rich = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/agent/devices/dog-p06/status")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "bootId": "boot-rich",
                            "firmwareVersion": "0.0.6",
                            "releaseId": "rel-p06",
                            "brainstemReady": true,
                            "strategyReady": true,
                            "canReadOnly": false,
                            "agentVersion": "0.2.0",
                            "agentGitSha": "99b917a",
                            "safety": {
                                "motorOutputEnabled": false,
                                "cmsState": "grounded",
                                "vbusMinV": 49.5,
                                "batteryPercent": 82,
                                "onlineMask": 4095,
                                "imuFresh": true
                            },
                            "localJob": {
                                "jobId": "job-local-1",
                                "origin": "cloud",
                                "releaseId": "rel-p06",
                                "phase": "waiting_safe_window",
                                "error": "vbus_below_44v"
                            }
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_rich.status(), StatusCode::OK);

        let r_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/devices/dog-p06/status")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_get.status(), StatusCode::OK);
        let rec: DeviceStatusRecord = serde_json::from_slice(
            &axum::body::to_bytes(r_get.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rec.agent_version.as_deref(), Some("0.2.0"));
        assert_eq!(rec.agent_git_sha.as_deref(), Some("99b917a"));
        let safety = rec.safety.expect("safety present");
        assert_eq!(safety.motor_output_enabled, Some(false));
        assert_eq!(safety.cms_state.as_deref(), Some("grounded"));
        assert_eq!(safety.vbus_min_v, Some(49.5));
        assert_eq!(safety.battery_percent, Some(82));
        assert_eq!(safety.online_mask, Some(4095));
        assert_eq!(safety.imu_fresh, Some(true));
        let local_job = rec.local_job.expect("localJob present");
        assert_eq!(local_job.job_id, "job-local-1");
        assert_eq!(local_job.origin, "cloud");
        assert_eq!(local_job.release_id, "rel-p06");
        assert_eq!(local_job.phase, "waiting_safe_window");
        assert_eq!(local_job.error.as_deref(), Some("vbus_below_44v"));

        // 3. Degraded heartbeat (brainstem down, no safety snapshot, localJob in recovery_required).
        let r_degraded = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/agent/devices/dog-p06/status")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "firmwareVersion": "0.0.6",
                            "brainstemReady": false,
                            "strategyReady": false,
                            "canReadOnly": false,
                            "agentVersion": "0.2.0",
                            "agentGitSha": "99b917a",
                            "localJob": {
                                "jobId": "job-rec-9",
                                "origin": "cloud",
                                "releaseId": "rel-p06",
                                "phase": "recovery_required",
                                "error": "rollback_health_failed"
                            }
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_degraded.status(), StatusCode::OK);
        let deg_rec: DeviceStatusRecord = serde_json::from_slice(
            &axum::body::to_bytes(r_degraded.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!deg_rec.brainstem_ready);
        assert!(deg_rec.safety.is_none());
        assert_eq!(
            deg_rec.local_job.as_ref().map(|j| j.phase.as_str()),
            Some("recovery_required")
        );
    }

    #[tokio::test]
    async fn admin_standalone_ota_self_upgrade_registration_dispatch_and_strict_isolation() {
        let dir = TestDir::new();
        let (mut cfg, signing_key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dog-3": {
                    "model": "THUNDER 01",
                    "hardwareRevision": "rdk-s100p",
                    "enabled": true,
                    "ring": "canary",
                    "tags": ["dog3"]
                }
            }),
            serde_json::json!({
                "manifestVersion": 1,
                "releaseId": "brainstem-1.0.0-stable",
                "channel": "stable",
                "sequence": 100,
                "version": "1.0.0",
                "issuedAtMs": 0,
                "expiresAtMs": 1800000,
                "model": "THUNDER 01",
                "hardwareRevision": "rdk-s100p",
                "minimumBootloaderVersion": "1.0.0",
                "minimumBrainstemVersion": "0.0.1",
                "minimumBatteryPercent": 20,
                "artifactUrl": "https://placeholder.invalid/bs",
                "artifactSizeBytes": 4096,
                "artifactSha256": "a".repeat(64),
                "keyId": "release-key-2026-01",
                "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 30000 },
                "artifactType": "brainstem_release"
            }),
            "firmware/stable/brainstem-1.0.0-stable/brainstem.tar.gz",
            "brainstem-1.0.0-stable",
        );
        cfg.app_download_base_url = Some("https://api.dosorobotics.com/ota".into());
        let token = cfg.verify_api_token.clone();
        let app = build_router(cfg).unwrap();

        let ota_payload = serde_json::json!({
            "manifest": {
                "manifestVersion": 1,
                "releaseId": "ota-0.1.1-stable",
                "channel": "stable",
                "sequence": 900,
                "version": "0.1.1",
                "issuedAtMs": 0,
                "expiresAtMs": 1800000,
                "model": "THUNDER 01",
                "hardwareRevision": "arm64-universal",
                "minimumBootloaderVersion": "1.0.0",
                "minimumBrainstemVersion": "0.0.1",
                "minimumBatteryPercent": 20,
                "artifactUrl": "https://placeholder.invalid/signed-at-dispatch",
                "artifactSizeBytes": 6_500_000,
                "artifactSha256": "e".repeat(64),
                "keyId": "release-key-2026-01",
                "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 30000 },
                "artifactType": "component_release",
                "component": "ota"
            },
            "objectKey": "components/ota/stable/ota-0.1.1-stable/ota.tar.gz"
        });

        // 1. Unauthenticated registration is rejected with 401.
        let r_unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&ota_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Admin standalone component == "ota" registers cleanly and defaults systemdUnit to doso-ota.service.
        let r_reg = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&ota_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_reg.status(), StatusCode::CREATED);
        let summary: ReleaseSummary = serde_json::from_slice(
            &axum::body::to_bytes(r_reg.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(summary.release_id, "ota-0.1.1-stable");
        assert_eq!(summary.artifact_type, ArtifactType::ComponentRelease);
        assert_eq!(summary.component.as_deref(), Some("ota"));

        // Persisted template must have normalized systemdUnit = doso-ota.service.
        let stored_tpl = load_release_template(dir.path(), "ota-0.1.1-stable").unwrap();
        assert_eq!(
            stored_tpl.manifest.systemd_unit.as_deref(),
            Some("doso-ota.service")
        );

        // Idempotent retry succeeds with 200 OK.
        let r_retry = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&ota_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_retry.status(), StatusCode::OK);

        // Explicit custom systemdUnit override is preserved when valid.
        let mut custom_unit_payload = ota_payload.clone();
        custom_unit_payload["manifest"]["releaseId"] = serde_json::json!("ota-0.1.2-qa");
        custom_unit_payload["manifest"]["channel"] = serde_json::json!("qa");
        custom_unit_payload["manifest"]["systemdUnit"] =
            serde_json::json!("doso-ota-canary.service");
        custom_unit_payload["objectKey"] =
            serde_json::json!("components/ota/qa/ota-0.1.2-qa/ota.tar.gz");
        let r_custom = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&custom_unit_payload).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_custom.status(), StatusCode::CREATED);
        let stored_custom = load_release_template(dir.path(), "ota-0.1.2-qa").unwrap();
        assert_eq!(
            stored_custom.manifest.systemd_unit.as_deref(),
            Some("doso-ota-canary.service")
        );

        // Invalid systemdUnit or invalid component name is rejected with 400.
        let mut bad_unit_payload = ota_payload.clone();
        bad_unit_payload["manifest"]["releaseId"] = serde_json::json!("ota-bad-unit");
        bad_unit_payload["manifest"]["systemdUnit"] = serde_json::json!("../evil.service");
        let r_bad_unit = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&bad_unit_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bad_unit.status(), StatusCode::BAD_REQUEST);

        let mut bad_comp_payload = ota_payload.clone();
        bad_comp_payload["manifest"]["releaseId"] = serde_json::json!("ota-bad-comp");
        bad_comp_payload["manifest"]["component"] = serde_json::json!("BadComp");
        let r_bad_comp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&bad_comp_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bad_comp.status(), StatusCode::BAD_REQUEST);

        // 3. Single-device manual job dispatch succeeds with signed OSS URL and doso-ota.service.
        let r_job = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dog-3/firmware/jobs")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "ota-0.1.1-stable",
                            "idempotencyKey": "idem-ota-self-upgrade-dog3"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_job.status(), StatusCode::ACCEPTED);
        let job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_job.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(job.release_id, "ota-0.1.1-stable");
        assert_eq!(job.phase, "scheduled");
        let decoded = job.manifest.decode(&signing_key.verifying_key()).unwrap();
        assert_eq!(decoded.artifact_type, ArtifactType::ComponentRelease);
        assert_eq!(decoded.component.as_deref(), Some("ota"));
        assert_eq!(decoded.systemd_unit.as_deref(), Some("doso-ota.service"));
        assert_eq!(decoded.hardware_revision, "rdk-s100p");
        assert!(
            decoded
                .artifact_url
                .contains("/components/ota/stable/ota-0.1.1-stable/ota.tar.gz?")
        );
        // LAN direct OTA / public catalog must still reject component == "ota".
        assert!(!doso_ota::is_public_direct_ota_allowed(&decoded));

        // 4. ReleaseBundle containing component == "ota" is strictly rejected via BOTH endpoints.
        let r_bundle_compose = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases/bundle")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "bundle-with-ota-1",
                            "version": "1.1.0",
                            "sequence": 910,
                            "channel": "stable",
                            "sourceReleaseIds": ["brainstem-1.0.0-stable", "ota-0.1.1-stable"]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bundle_compose.status(), StatusCode::BAD_REQUEST);
        let err_compose: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_bundle_compose.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(err_compose["error"]["code"], "bundle_component_invalid");

        let direct_ota_bundle = serde_json::json!({
            "manifest": {
                "manifestVersion": 1,
                "releaseId": "bundle-direct-ota-1",
                "channel": "stable",
                "sequence": 911,
                "version": "1.1.1",
                "issuedAtMs": 0,
                "expiresAtMs": 1800000,
                "model": "THUNDER 01",
                "hardwareRevision": "rdk-s100p",
                "minimumBootloaderVersion": "1.0.0",
                "minimumBrainstemVersion": "0.0.1",
                "minimumBatteryPercent": 20,
                "artifactUrl": "",
                "artifactSizeBytes": 0,
                "artifactSha256": "",
                "keyId": "release-key-2026-01",
                "rollbackPolicy": { "mode": "automatic", "healthTimeoutMs": 30000 },
                "artifactType": "release_bundle",
                "bundleItems": [
                    {
                        "component": "ota",
                        "version": "0.1.1",
                        "artifactUrl": "https://placeholder.invalid/ota",
                        "artifactSizeBytes": 6_500_000,
                        "artifactSha256": "e".repeat(64),
                        "artifactType": "component_release"
                    }
                ]
            },
            "objectKey": "",
            "bundleObjectKeys": {
                "ota": "components/ota/stable/ota-0.1.1-stable/ota.tar.gz"
            }
        });
        let r_bundle_direct = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&direct_ota_bundle).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bundle_direct.status(), StatusCode::BAD_REQUEST);
        let err_direct: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(r_bundle_direct.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(err_direct["error"]["code"], "bundle_item_invalid");

        // 5. Unauthenticated GET /v1/public/firmware/latest & /download strictly exclude component == "ota"
        // even though ota-0.1.1-stable is channel=stable with higher sequence (900 > 100).
        let r_pub_latest = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(
                        "/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pub_latest.status(), StatusCode::OK);
        let pub_latest: PublicFirmwareLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_pub_latest.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pub_latest.release.release_id, "brainstem-1.0.0-stable");
        assert!(
            pub_latest
                .available_releases
                .iter()
                .all(|r| r.component.as_deref() != Some("ota"))
        );

        let r_pub_by_id = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p&release_id=ota-0.1.1-stable")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pub_by_id.status(), StatusCode::NOT_FOUND);

        let r_pub_dl = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/download?release_id=ota-0.1.1-stable")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pub_dl.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn public_firmware_latest_prefers_bundle_then_brainstem_and_supports_component_filter() {
        let dir = TestDir::new();
        let mut bs = base_template_manifest("rel-bs-0-0-9", 0, 0);
        bs["channel"] = serde_json::json!("stable");
        bs["sequence"] = serde_json::json!(10);
        bs["version"] = serde_json::json!("0.0.9");
        let (config, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            bs,
            "firmware/stable/rel-bs-0-0-9/brainstem.tar.gz",
            "rel-bs-0-0-9",
        );
        let token = config.verify_api_token.clone();
        let app = build_router(config).unwrap();

        let mut lingtu_m = base_template_manifest("lingtu-v0.0.1", 0, 0);
        lingtu_m["channel"] = serde_json::json!("stable");
        lingtu_m["artifactType"] = serde_json::json!("component_release");
        lingtu_m["component"] = serde_json::json!("lingtu");
        lingtu_m["version"] = serde_json::json!("0.0.1");
        lingtu_m["sequence"] = serde_json::json!(11);
        lingtu_m["artifactSizeBytes"] = serde_json::json!(225_000_000u64);
        let r_lt = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "manifest": lingtu_m,
                            "objectKey": "components/lingtu/stable/lingtu-v0.0.1/lingtu.tar.gz"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_lt.status(), StatusCode::CREATED);

        // 1. Default without bundle must still prefer brainstem even when lingtu has higher sequence.
        let r_default = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(
                        "/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_default.status(), StatusCode::OK);
        let default_parsed: PublicFirmwareLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_default.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(default_parsed.release.release_id, "rel-bs-0-0-9");
        assert_eq!(default_parsed.available_releases.len(), 2);

        // 2. ?component=lingtu selects the latest lingtu release, while still listing all eligible releases.
        let r_comp_lt = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p&component=lingtu")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_comp_lt.status(), StatusCode::OK);
        let comp_lt: PublicFirmwareLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_comp_lt.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(comp_lt.release.release_id, "lingtu-v0.0.1");
        assert_eq!(comp_lt.available_releases.len(), 2);

        // 3. ?component=brainstem explicitly selects brainstem.
        let r_comp_bs = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p&component=brainstem")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_comp_bs.status(), StatusCode::OK);
        let comp_bs: PublicFirmwareLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_comp_bs.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(comp_bs.release.release_id, "rel-bs-0-0-9");

        // 4. ?component=nonexistent returns 404.
        let r_missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p&component=nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_missing.status(), StatusCode::NOT_FOUND);

        // 5. Register a release_bundle: default selection prioritizes ReleaseBundle over BrainstemRelease.
        let r_bundle = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases/bundle")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "releaseId": "bundle-stable-0-1",
                            "version": "1.0.0",
                            "sequence": 9,
                            "channel": "stable",
                            "sourceReleaseIds": ["rel-bs-0-0-9", "lingtu-v0.0.1"]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bundle.status(), StatusCode::CREATED);

        let r_bundle_default = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(
                        "/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_bundle_default.status(), StatusCode::OK);
        let bundle_default: PublicFirmwareLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_bundle_default.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(bundle_default.release.release_id, "bundle-stable-0-1");
    }

    #[tokio::test]
    async fn release_pause_resume_and_revoke_kill_switch_stops_public_rollout_and_agent_immediately()
     {
        let dir = TestDir::new();
        let mut v10 = base_template_manifest("bs-v0.0.10", 0, 1_800_000);
        v10["channel"] = serde_json::json!("stable");
        v10["sequence"] = serde_json::json!(10);
        v10["version"] = serde_json::json!("0.0.10");
        let (mut cfg, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "canary-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary" },
                "manual-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "prod" }
            }),
            v10,
            "firmware/stable/bs-v0.0.10/brainstem.tar.gz",
            "bs-v0.0.10",
        );
        cfg.rollout_auto_dispatch = true;
        let token = cfg.verify_api_token.clone();
        let app = build_router(cfg).unwrap();

        let mut v11 = base_template_manifest("bs-v0.0.11", 0, 1_800_000);
        v11["channel"] = serde_json::json!("stable");
        v11["sequence"] = serde_json::json!(11);
        v11["version"] = serde_json::json!("0.0.11");
        let r_reg = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "manifest": v11,
                            "objectKey": "firmware/stable/bs-v0.0.11/brainstem.tar.gz"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_reg.status(), StatusCode::CREATED);

        // Start a manual job and an active rollout on bs-v0.0.11.
        let r_job = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/manual-1/firmware/jobs")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"releaseId":"bs-v0.0.11","idempotencyKey":"k-v11"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_job.status(), StatusCode::ACCEPTED);
        let manual_job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_job.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        let r_ro = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "rolloutId": "ro-v11",
                            "releaseId": "bs-v0.0.11",
                            "stages": [{ "name": "canary", "ring": "canary", "percent": 100 }]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ro.status(), StatusCode::CREATED);

        // 1. Pause bs-v0.0.11 -> pauses rollout, hides from public/latest (falls back to v10), blocks download/start/refresh/dispatch.
        let r_pause = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases/bs-v0.0.11/pause")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"reason":"investigating_boot_lag"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pause.status(), StatusCode::OK);
        let pause_res: ReleaseLifecycleResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_pause.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pause_res.release.status, ReleaseStatus::Paused);
        assert_eq!(pause_res.affected_rollout_ids, vec!["ro-v11"]);

        // Public /latest falls back to active bs-v0.0.10.
        let r_pub_default = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(
                        "/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pub_default.status(), StatusCode::OK);
        let pub_default: PublicFirmwareLatestResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_pub_default.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pub_default.release.release_id, "bs-v0.0.10");

        // Explicit public ?release_id=bs-v0.0.11 and download return 409 release_paused.
        let r_pub_paused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/latest?model=THUNDER%2001&hardware_revision=rdk-s100p&release_id=bs-v0.0.11")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pub_paused.status(), StatusCode::CONFLICT);
        let r_dl_paused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/download?release_id=bs-v0.0.11")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dl_paused.status(), StatusCode::CONFLICT);

        // Agent next-job does NOT dispatch paused release; refresh=1 omits manifest.
        let r_next_paused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/manual-1/next-job")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_next_paused.status(), StatusCode::NO_CONTENT);

        let r_read_paused = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/v1/agent/devices/manual-1/jobs/{}?refresh=1",
                        manual_job.job_id
                    ))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_read_paused.status(), StatusCode::OK);
        let read_paused: AgentJobStatusResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_read_paused.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!read_paused.terminal);
        assert!(read_paused.manifest.is_none());

        // Cannot resume rollout while release is paused -> 409.
        let r_ro_resume_blocked = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts/ro-v11/resume")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ro_resume_blocked.status(), StatusCode::CONFLICT);

        // 2. Resume release -> Active again, rollout can resume.
        let r_resume = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases/bs-v0.0.11/resume")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_resume.status(), StatusCode::OK);
        let r_ro_resume_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts/ro-v11/resume")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ro_resume_ok.status(), StatusCode::OK);

        // 3. Revoke bs-v0.0.11 -> irreversible kill-switch aborts rollout, cancels pre-switch job, returns 410 Gone publicly.
        let r_revoke = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases/bs-v0.0.11/revoke")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"reason":"critical_gait_regression"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_revoke.status(), StatusCode::OK);
        let revoke_res: ReleaseLifecycleResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_revoke.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(revoke_res.release.status, ReleaseStatus::Revoked);
        assert_eq!(revoke_res.affected_rollout_ids, vec!["ro-v11"]);
        assert_eq!(
            revoke_res.cancelled_job_ids,
            vec![manual_job.job_id.clone()]
        );

        // Agent status check gets 200 { terminal: true, phase: "cancelled", manifest: None } (works with v0.1.5 agents!).
        let r_read_revoked = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/v1/agent/devices/manual-1/jobs/{}?refresh=1",
                        manual_job.job_id
                    ))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_read_revoked.status(), StatusCode::OK);
        let read_revoked: AgentJobStatusResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_read_revoked.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(read_revoked.terminal);
        assert_eq!(read_revoked.phase, "cancelled");
        assert!(read_revoked.manifest.is_none());

        // Public download & explicit latest return 410 Gone; resume returns 409 Conflict.
        let r_dl_revoked = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/public/firmware/download?release_id=bs-v0.0.11")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dl_revoked.status(), StatusCode::GONE);

        let r_resume_revoked = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases/bs-v0.0.11/resume")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_resume_revoked.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn rollout_enforces_channel_ring_isolation_device_allowlist_and_cancels_jobs_on_abort() {
        let dir = TestDir::new();
        let mut qa_rel = base_template_manifest("bs-qa-1", 0, 1_800_000);
        qa_rel["channel"] = serde_json::json!("qa");
        qa_rel["sequence"] = serde_json::json!(20);
        let (mut cfg, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "canary-allow": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary" },
                "canary-deny": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "canary" },
                "dev-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true, "ring": "dev" }
            }),
            qa_rel,
            "firmware/qa/bs-qa-1/brainstem.tar.gz",
            "bs-qa-1",
        );
        cfg.rollout_auto_dispatch = true;
        let token = cfg.verify_api_token.clone();
        let app = build_router(cfg).unwrap();

        // 1. QA release MUST be rejected from targeting prod ring.
        let r_qa_prod = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "rolloutId": "ro-bad-qa-prod",
                            "releaseId": "bs-qa-1",
                            "stages": [{ "name": "prod", "ring": "prod", "percent": 100 }]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_qa_prod.status(), StatusCode::CONFLICT);

        // Register a dev channel release: rejected for canary ring, allowed for dev ring.
        let mut dev_rel = base_template_manifest("bs-dev-1", 0, 1_800_000);
        dev_rel["channel"] = serde_json::json!("dev");
        dev_rel["sequence"] = serde_json::json!(21);
        let r_dev_reg = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "manifest": dev_rel,
                            "objectKey": "firmware/dev/bs-dev-1/brainstem.tar.gz"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dev_reg.status(), StatusCode::CREATED);

        let r_dev_canary = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "rolloutId": "ro-bad-dev-canary",
                            "releaseId": "bs-dev-1",
                            "stages": [{ "name": "canary", "ring": "canary", "percent": 100 }]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dev_canary.status(), StatusCode::CONFLICT);

        // 2. Per-device allowlist: only canary-allow receives job; canary-deny gets 204.
        let r_allow = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "rolloutId": "ro-allowlist",
                            "releaseId": "bs-qa-1",
                            "targetDeviceIds": ["canary-allow"],
                            "stages": [{ "name": "canary", "ring": "canary", "percent": 100 }]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_allow.status(), StatusCode::CREATED);

        let r_deny = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/canary-deny/next-job")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_deny.status(), StatusCode::NO_CONTENT);

        let r_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/canary-allow/next-job")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_ok.status(), StatusCode::OK);
        let ro_job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_ok.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        // 3. Pausing rollout blocks re-dispatching the already-scheduled rollout job!
        let r_pause_ro = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts/ro-allowlist/pause")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pause_ro.status(), StatusCode::OK);

        let r_blocked_after_pause = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/agent/devices/canary-allow/next-job")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_blocked_after_pause.status(), StatusCode::NO_CONTENT);

        // 4. Aborting rollout immediately cancels pre-switch rollout job!
        let r_abort = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/rollouts/ro-allowlist/abort")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_abort.status(), StatusCode::OK);

        let r_job_after_abort = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/v1/agent/devices/canary-allow/jobs/{}",
                        ro_job.job_id
                    ))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_job_after_abort.status(), StatusCode::OK);
        let status_after_abort: AgentJobStatusResponse = serde_json::from_slice(
            &axum::body::to_bytes(r_job_after_abort.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(status_after_abort.terminal);
        assert_eq!(status_after_abort.phase, "cancelled");
    }

    #[tokio::test]
    async fn register_release_enforces_monotonic_sequence_per_track_and_scrubs_job_audit_trail() {
        let dir = TestDir::new();
        let (cfg, _key) = write_test_env(
            dir.path(),
            serde_json::json!({
                "dog-1": { "model": "THUNDER 01", "hardwareRevision": "rdk-s100p", "enabled": true }
            }),
            base_template_manifest("bs-seq-7", 0, 1_800_000),
            "firmware/qa/bs-seq-7/brainstem.tar.gz",
            "bs-seq-7",
        );
        let token = cfg.verify_api_token.clone();
        let app = build_router(cfg).unwrap();

        // 1. Same track with sequence <= 7 -> 409 release_sequence_not_monotonic.
        let mut stale_bs = base_template_manifest("bs-seq-6", 0, 1_800_000);
        stale_bs["sequence"] = serde_json::json!(6);
        let r_stale = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "manifest": stale_bs,
                            "objectKey": "firmware/qa/bs-seq-6/brainstem.tar.gz"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_stale.status(), StatusCode::CONFLICT);

        // 2. Independent policy track with sequence 1 succeeds!
        let mut pol = base_template_manifest("pol-flat-1", 0, 1_800_000);
        pol["artifactType"] = serde_json::json!("policy_package");
        pol["policySlot"] = serde_json::json!("flat");
        pol["sequence"] = serde_json::json!(1);
        let r_pol = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/releases")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "manifest": pol,
                            "objectKey": "policies/qa/pol-flat-1/flat.tar.gz"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_pol.status(), StatusCode::CREATED);

        // 3. Start job, report download error with leaked OSS query string, then waiting_safe_window, then succeeded.
        let r_start = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/devices/dog-1/firmware/jobs")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"releaseId":"bs-seq-7","idempotencyKey":"k-audit"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let job: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_start.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(job.phase_history.len(), 1);
        assert_eq!(job.phase_history[0].phase, "scheduled");

        let r_dl_warn = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/agent/devices/dog-1/jobs/{}/report", job.job_id))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "phase": "waiting_safe_window",
                            "bytesDownloaded": 128,
                            "message": "retry after https://bucket.oss-cn-shanghai.aliyuncs.com/a.tar.gz?OSSAccessKeyId=LTAI_FAKE&Expires=999&Signature=SECRET_SIG Bearer tok_secret_123"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_dl_warn.status(), StatusCode::OK);
        let job_warn: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_dl_warn.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let msg_warn = job_warn.message.as_deref().unwrap_or("");
        assert!(!msg_warn.contains("LTAI_FAKE"));
        assert!(!msg_warn.contains("SECRET_SIG"));
        assert!(!msg_warn.contains("tok_secret_123"));
        assert!(msg_warn.contains("?<redacted>"));
        assert!(msg_warn.contains("Bearer <redacted>"));

        // Advance cleanly to succeeded without message -> stale message cleared, history preserved!
        let r_done = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/agent/devices/dog-1/jobs/{}/report", job.job_id))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"phase":"succeeded","bytesDownloaded":128,"currentVersion":"1.0.1-rust"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_done.status(), StatusCode::OK);
        let job_done: Job = serde_json::from_slice(
            &axum::body::to_bytes(r_done.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(job_done.message.is_none());
        let phases: Vec<&str> = job_done
            .phase_history
            .iter()
            .map(|e| e.phase.as_str())
            .collect();
        assert_eq!(
            phases,
            vec!["scheduled", "waiting_safe_window", "succeeded"]
        );

        // 4. Device safety snapshot accepts lowVoltageLockout + batteryAlert and scrubs localJob.error.
        let r_status = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/agent/devices/dog-1/status")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "firmwareVersion": "1.0.1-rust",
                            "brainstemReady": true,
                            "strategyReady": true,
                            "safety": {
                                "motorOutputEnabled": false,
                                "cmsState": "grounded",
                                "vbusMinV": 42.5,
                                "lowVoltageLockout": true,
                                "batteryAlert": "critical"
                            },
                            "localJob": {
                                "jobId": "j-1",
                                "origin": "cloud",
                                "releaseId": "bs-seq-7",
                                "phase": "failed",
                                "error": "fetch https://oss.example/f.tar.gz?Signature=LEAK"
                            }
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_status.status(), StatusCode::OK);
        let status_rec: DeviceStatusRecord = serde_json::from_slice(
            &axum::body::to_bytes(r_status.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let safety = status_rec.safety.unwrap();
        assert_eq!(safety.low_voltage_lockout, Some(true));
        assert_eq!(safety.battery_alert.as_deref(), Some("critical"));
        let lj_err = status_rec.local_job.unwrap().error.unwrap();
        assert!(!lj_err.contains("LEAK"));
        assert!(lj_err.contains("?<redacted>"));
    }
}
