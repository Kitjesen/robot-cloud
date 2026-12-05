pub mod archive;
pub mod board;
pub mod cloud;
mod download;
pub mod hardware;
mod health;
pub mod hotspot;
mod manifest;
pub mod policy;
mod server;
mod store;
pub mod system_slot;
pub mod wifi;

pub use board::{
    BOARD_PROFILE_ENV, BoardProfile, DEFAULT_BOARD_PROFILE_PATH, SystemSlotBackendKind,
};
pub use cloud::{
    CloudClient, CloudJobReport, CloudJobStatus, CloudNextJob, CloudPollConfig,
    DeviceLocalJobSnapshot, DeviceSafetySnapshot, DeviceStatusReport, ReportJobOutcome,
    agent_git_sha, collect_device_status_report, report_device_status_once,
};
pub use hardware::{
    CameraHardwareStatus, HardwareProbeConfig, HardwareStatusCache, HardwareStatusReport,
    ImuHardwareStatus, LidarHardwareStatus, MotorsHardwareStatus, VoiceHardwareStatus,
};
pub use health::{
    ComponentHttpHealthCheck, HealthCheck, HealthReport, HttpSafetyPreCheck, SafetyPreCheck,
    SafetyStatus, SystemHealthCheck, decode_signed_health,
};
pub use hotspot::{
    DEFAULT_AVAHI_SERVICE_FILE, DEFAULT_HOTSPOT_IDENTITY_FILE, DEFAULT_HOTSPOT_PASSWORD,
    DEFAULT_HOTSPOT_RELOAD_DELAY_MS, HotspotPasswordRequest, HotspotPasswordResponse,
    HotspotPasswordUpdateOutcome, HotspotSsidRequest, HotspotSsidResponse,
    HotspotSsidUpdateOutcome, HotspotStatusResponse, MAX_HOTSPOT_PASSWORD_LEN,
    MAX_HOTSPOT_SSID_SUFFIX_LEN, MIN_HOTSPOT_PASSWORD_LEN, MIN_HOTSPOT_SSID_SUFFIX_LEN,
};
pub use manifest::{
    ArtifactType, BundleItem, DeltaSpec, Manifest, ManifestEnvelope, RollbackPolicy,
    compare_core_versions, compare_versions, hardware_revision_matches,
    hardware_revision_matches_any, is_admin_only_component, is_public_direct_ota_allowed,
    is_universal_hardware_revision, normalize_version, policy_bundle_component_key,
    validate_component_name, validate_policy_slot, validate_requires, validate_semver,
    validate_unit_name,
};
pub use policy::{PolicyAdminClient, PolicyPushFailure, PolicyPushResponse};
pub use server::{
    ServerOptions, build_router, build_router_with_options, serve, serve_with_cloud,
    serve_with_options,
};
pub use store::{
    ALLOWED_REMOTE_UNITS, ALLOWED_ROLLBACK_COMPONENTS, BootIdSnapshotInputs, ComponentLayout,
    DEFAULT_BRAINSTEM_UNIT, DEFAULT_KEEP_HISTORY, DEFAULT_MIN_VBUS_V, DEFAULT_OTA_LOCK_STALE_SECS,
    DEFAULT_OTA_UNIT, DeviceProfile, DownloadItemPlan, DownloadPlan, InspectOutput, Job, JobOrigin,
    JobPhase, LiveSafetySummary, LocalUploadTarget, OTA_IN_PROGRESS_FILENAME, OtaInProgressLock,
    OtaLockGuard, PendingSelfUpgrade, PreparedReleaseInstall, ReleaseIdentity, SafetyDecision,
    SafetyGateInputs, ServiceActiveCheckFn, ServiceRestarter, Slot, SystemdRestarter, Updater,
    UpdaterConfig, atomic_swap_link, evaluate_safety_status, gc_old_releases,
    is_systemd_unit_active, read_link_target, read_release_identity, read_release_version,
    resolve_link_target, summarize_live_safety,
};
pub use system_slot::{
    RaucSlotBackend, StagedSystemImage, SystemSlotBackend, SystemSlotId, SystemSlotStatus,
    UBootAbSlotBackend, UserspaceOnlyBackend, system_slot_backend_for_kind,
};
pub use wifi::{
    CmdOutput, NmcliRunner, SelfLoopRemediation, SystemNmcliRunner, WifiConnectRequest,
    WifiConnectResponse, WifiForgetRequest, WifiForgetResponse, WifiNetworkEntry, WifiScanResponse,
    WifiStatusResponse, remediate_self_hotspot_loop,
};
