use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const DEFAULT_COMMAND_TTL_SECS: u64 = 600;
pub const MAX_COMMAND_TTL_SECS: u64 = 3600;
pub const MAX_COMMAND_OUTPUT_BYTES: usize = 32 * 1024;
pub const MAX_COMMAND_ERROR_BYTES: usize = 2048;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteCommandKind {
    CollectLogs,
    RestartService,
    RollbackFirmware,
    StatusRefresh,
    OpsTunnelEnsure,
    #[serde(rename = "clear_recovery")]
    ClearRecovery,
}

impl RemoteCommandKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CollectLogs => "collect_logs",
            Self::RestartService => "restart_service",
            Self::RollbackFirmware => "rollback_firmware",
            Self::StatusRefresh => "status_refresh",
            Self::OpsTunnelEnsure => "ops_tunnel_ensure",
            Self::ClearRecovery => "clear_recovery",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteCommandStatus {
    Pending,
    Dispatched,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Expired,
}

impl RemoteCommandStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Expired
        )
    }

    pub fn is_deliverable(&self) -> bool {
        matches!(self, Self::Pending | Self::Dispatched)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateCommandRequest {
    pub kind: RemoteCommandKind,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub lines: Option<u16>,
    #[serde(default)]
    pub component: Option<String>,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentCommandReportRequest {
    pub status: RemoteCommandStatus,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteCommand {
    pub command_id: String,
    pub device_id: String,
    pub kind: RemoteCommandKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    pub status: RemoteCommandStatus,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub expires_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn validate_command_id(raw: &str) -> Result<&str> {
    let id = raw.trim();
    ensure!(
        !id.is_empty()
            && id.len() <= 96
            && !id.starts_with('.')
            && !id.contains("..")
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "command_id_invalid"
    );
    Ok(id)
}

pub fn validate_remote_unit(raw: &str) -> Result<String> {
    let unit = raw.trim();
    ensure!(
        ALLOWED_REMOTE_UNITS.contains(&unit),
        "remote_unit_not_allowed"
    );
    Ok(unit.to_string())
}

pub fn validate_rollback_component(raw: &str) -> Result<String> {
    let comp = raw.trim();
    ensure!(
        matches!(
            comp,
            "brainstem" | "ota" | "cloud-link" | "voice" | "lingtu"
        ),
        "rollback_component_not_allowed"
    );
    Ok(comp.to_string())
}

pub fn build_command(
    device_id: &str,
    req: CreateCommandRequest,
    now_ms: i64,
) -> Result<RemoteCommand> {
    let ttl_secs = req
        .ttl_seconds
        .unwrap_or(DEFAULT_COMMAND_TTL_SECS)
        .clamp(30, MAX_COMMAND_TTL_SECS);
    let (unit, lines, component) = match req.kind {
        RemoteCommandKind::CollectLogs => {
            let unit = validate_remote_unit(
                req.unit
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("doso-brainstem.service"),
            )?;
            let lines = req.lines.unwrap_or(100).clamp(20, 300);
            (Some(unit), Some(lines), None)
        }
        RemoteCommandKind::RestartService => {
            let raw_unit = req
                .unit
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("remote_unit_required"))?;
            let unit = validate_remote_unit(raw_unit)?;
            (Some(unit), None, None)
        }
        RemoteCommandKind::RollbackFirmware => {
            let comp = validate_rollback_component(
                req.component
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("brainstem"),
            )?;
            (None, None, Some(comp))
        }
        RemoteCommandKind::StatusRefresh => (None, None, None),
        RemoteCommandKind::OpsTunnelEnsure => {
            (Some("doso-ops-tunnel.service".to_string()), None, None)
        }
        RemoteCommandKind::ClearRecovery => (None, None, None),
    };

    Ok(RemoteCommand {
        command_id: format!("cmd-{}", Uuid::new_v4().simple()),
        device_id: device_id.to_string(),
        kind: req.kind,
        unit,
        lines,
        component,
        status: RemoteCommandStatus::Pending,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        expires_at_ms: now_ms.saturating_add((ttl_secs as i64).saturating_mul(1000)),
        output: None,
        error: None,
    })
}

pub fn truncate_utf8(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = raw[..end].to_string();
    out.push_str("\n...[truncated]");
    out
}

pub fn expire_stale_commands(
    root: &Path,
    commands: &mut HashMap<String, RemoteCommand>,
    now_ms: i64,
) {
    let mut expired_ids = Vec::new();
    for (id, cmd) in commands.iter_mut() {
        if !cmd.status.is_terminal() && now_ms > cmd.expires_at_ms {
            cmd.status = RemoteCommandStatus::Expired;
            cmd.updated_at_ms = now_ms;
            cmd.error = Some("command_expired_before_execution".into());
            expired_ids.push(id.clone());
        }
    }
    for id in expired_ids {
        if let Some(cmd) = commands.get(&id) {
            let _ = persist_command(root, cmd);
        }
    }
}

fn command_path(root: &Path, command_id: &str) -> PathBuf {
    root.join("commands").join(format!("{command_id}.json"))
}

pub fn load_commands(root: &Path) -> Result<HashMap<String, RemoteCommand>> {
    let mut out = HashMap::new();
    let dir = root.join("commands");
    if !dir.exists() {
        return Ok(out);
    }
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(cmd) = serde_json::from_slice::<RemoteCommand>(&bytes)
        {
            out.insert(cmd.command_id.clone(), cmd);
        }
    }
    Ok(out)
}

pub fn persist_command(root: &Path, cmd: &RemoteCommand) -> Result<()> {
    let path = command_path(root, &cmd.command_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", Uuid::new_v4().simple()));
    let payload = serde_json::to_vec_pretty(cmd)?;
    fs::write(&tmp, &payload).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("rename {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_allowlisted_units_and_builds_commands() {
        let cmd = build_command(
            "dog-1",
            CreateCommandRequest {
                kind: RemoteCommandKind::CollectLogs,
                unit: Some("doso-ota.service".into()),
                lines: Some(500),
                component: None,
                ttl_seconds: Some(120),
            },
            1_000,
        )
        .unwrap();
        assert_eq!(cmd.unit.as_deref(), Some("doso-ota.service"));
        assert_eq!(cmd.lines, Some(300));
        assert_eq!(cmd.expires_at_ms, 121_000);

        let bad = build_command(
            "dog-1",
            CreateCommandRequest {
                kind: RemoteCommandKind::RestartService,
                unit: Some("sshd.service".into()),
                lines: None,
                component: None,
                ttl_seconds: None,
            },
            1_000,
        );
        assert!(bad.is_err());
    }

    #[test]
    fn expires_stale_pending_commands_and_persists() {
        let dir = std::env::temp_dir().join(format!("doso-cmd-test-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let cmd = build_command(
            "dog-1",
            CreateCommandRequest {
                kind: RemoteCommandKind::OpsTunnelEnsure,
                unit: None,
                lines: None,
                component: None,
                ttl_seconds: Some(30),
            },
            1_000,
        )
        .unwrap();
        persist_command(&dir, &cmd).unwrap();
        let mut loaded = load_commands(&dir).unwrap();
        assert_eq!(loaded.len(), 1);
        expire_stale_commands(&dir, &mut loaded, 40_000);
        assert_eq!(
            loaded.get(&cmd.command_id).unwrap().status,
            RemoteCommandStatus::Expired
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_and_serializes_clear_recovery_command() {
        let req: CreateCommandRequest =
            serde_json::from_str(r#"{"kind":"clear_recovery","ttlSeconds":180}"#).unwrap();
        assert_eq!(req.kind, RemoteCommandKind::ClearRecovery);
        assert_eq!(req.kind.as_str(), "clear_recovery");
        let cmd = build_command("dog-3", req, 5_000).unwrap();
        assert_eq!(cmd.kind, RemoteCommandKind::ClearRecovery);
        assert!(cmd.unit.is_none());
        assert!(cmd.lines.is_none());
        assert!(cmd.component.is_none());
        assert_eq!(cmd.status, RemoteCommandStatus::Pending);
        assert_eq!(cmd.expires_at_ms, 185_000);
        let encoded = serde_json::to_value(&cmd).unwrap();
        assert_eq!(encoded["kind"], "clear_recovery");
    }

    #[test]
    fn allows_voice_and_lingtu_units_and_rollback_components() {
        for unit in [
            "lt-stack.target",
            "lt-host.service",
            "doso-voice.service",
            "doso-voice-api.service",
        ] {
            let restart = build_command(
                "dog-3",
                CreateCommandRequest {
                    kind: RemoteCommandKind::RestartService,
                    unit: Some(unit.into()),
                    lines: None,
                    component: None,
                    ttl_seconds: None,
                },
                2_000,
            )
            .unwrap();
            assert_eq!(restart.unit.as_deref(), Some(unit));

            let logs = build_command(
                "dog-3",
                CreateCommandRequest {
                    kind: RemoteCommandKind::CollectLogs,
                    unit: Some(unit.into()),
                    lines: Some(50),
                    component: None,
                    ttl_seconds: None,
                },
                2_000,
            )
            .unwrap();
            assert_eq!(logs.unit.as_deref(), Some(unit));
        }

        for comp in ["voice", "lingtu", "brainstem", "ota", "cloud-link"] {
            let rb = build_command(
                "dog-3",
                CreateCommandRequest {
                    kind: RemoteCommandKind::RollbackFirmware,
                    unit: None,
                    lines: None,
                    component: Some(comp.into()),
                    ttl_seconds: None,
                },
                2_000,
            )
            .unwrap();
            assert_eq!(rb.component.as_deref(), Some(comp));
        }

        assert!(
            build_command(
                "dog-3",
                CreateCommandRequest {
                    kind: RemoteCommandKind::RollbackFirmware,
                    unit: None,
                    lines: None,
                    component: Some("fw-esp32".into()),
                    ttl_seconds: None,
                },
                2_000,
            )
            .is_err()
        );
    }
}
