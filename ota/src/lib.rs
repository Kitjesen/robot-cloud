pub mod archive;
pub mod cloud;
mod download;
mod health;
mod manifest;
pub mod policy;
mod server;
mod store;

pub use cloud::{CloudClient, CloudJobReport, CloudNextJob, CloudPollConfig};
pub use health::{
    ComponentHttpHealthCheck, HealthCheck, HealthReport, HttpSafetyPreCheck, SafetyPreCheck,
    SafetyStatus, SystemHealthCheck, decode_signed_health,
};
pub use manifest::{
    ArtifactType, BundleItem, DeltaSpec, Manifest, ManifestEnvelope, RollbackPolicy,
    compare_core_versions, compare_versions, hardware_revision_matches, is_admin_only_component,
    is_public_direct_ota_allowed, is_universal_hardware_revision, policy_bundle_component_key,
    validate_component_name, validate_policy_slot, validate_requires, validate_semver,
    validate_unit_name,
};
pub use policy::{PolicyAdminClient, PolicyPushFailure, PolicyPushResponse};
pub use server::{
    ServerOptions, build_router, build_router_with_options, serve, serve_with_cloud,
    serve_with_options,
};
pub use store::{
    ComponentLayout, DEFAULT_KEEP_HISTORY, DEFAULT_MIN_VBUS_V, DEFAULT_OTA_UNIT, DeviceProfile,
    Job, JobPhase, LiveSafetySummary, LocalUploadTarget, PendingSelfUpgrade, SafetyDecision,
    ServiceRestarter, Slot, SystemdRestarter, Updater, UpdaterConfig, atomic_swap_link,
    gc_old_releases, read_link_target, summarize_live_safety,
};
