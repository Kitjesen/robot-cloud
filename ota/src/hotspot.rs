use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::wifi::{InterfacePlan, NmcliRunner, clean_opt, detect_interface_plan, read_device_ipv4};

pub const DEFAULT_HOTSPOT_PASSWORD: &str = "dosorobotics";
pub const DEFAULT_HOTSPOT_IDENTITY_FILE: &str = "/etc/doso/hotspot-identity.env";
pub const DEFAULT_AVAHI_SERVICE_FILE: &str = "/etc/avahi/services/doso-robot.service";
pub const MIN_HOTSPOT_PASSWORD_LEN: usize = 8;
pub const MAX_HOTSPOT_PASSWORD_LEN: usize = 63;
pub const MIN_HOTSPOT_SSID_SUFFIX_LEN: usize = 2;
pub const MAX_HOTSPOT_SSID_SUFFIX_LEN: usize = 24;
pub const DEFAULT_HOTSPOT_RELOAD_DELAY_MS: u64 = 350;

pub fn default_identity_path() -> PathBuf {
    std::env::var("DOSO_HOTSPOT_IDENTITY_FILE")
        .ok()
        .and_then(|v| clean_opt(&v))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_HOTSPOT_IDENTITY_FILE))
}

pub fn default_avahi_service_path() -> PathBuf {
    std::env::var("DOSO_AVAHI_SERVICE_FILE")
        .ok()
        .and_then(|v| clean_opt(&v))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_AVAHI_SERVICE_FILE))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HotspotStatusResponse {
    pub available: bool,
    pub active: bool,
    /// `"dual"`, `"single"`, or `"none"`.
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub band: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<u16>,
    pub secured: bool,
    pub using_default_password: bool,
    pub min_password_length: usize,
    pub max_password_length: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HotspotPasswordRequest {
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub reset_to_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HotspotPasswordResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    pub using_default_password: bool,
    pub identity_persisted: bool,
    pub reload_scheduled: bool,
    pub reload_delay_ms: u64,
    pub status: HotspotStatusResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotspotPasswordUpdateOutcome {
    pub response: HotspotPasswordResponse,
    /// NetworkManager connection name to bounce asynchronously after HTTP 200 is sent.
    pub reload_connection: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HotspotSsidRequest {
    pub ssid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HotspotSsidResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_ssid: Option<String>,
    pub ssid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    pub identity_persisted: bool,
    pub avahi_synced: bool,
    pub reload_scheduled: bool,
    pub reload_delay_ms: u64,
    pub status: HotspotStatusResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotspotSsidUpdateOutcome {
    pub response: HotspotSsidResponse,
    /// NetworkManager connection name to bounce asynchronously after HTTP 200 is sent.
    pub reload_connection: Option<String>,
}

/// Validates and normalizes a DOSO robot hotspot SSID.
/// Enforces `DOSO-` or `DOSO_` prefix + 2..=24 ASCII `[A-Za-z0-9_-]` chars so the
/// DOSO App hotspot radar always discovers the robot and never collides with generic routers.
pub fn validate_hotspot_ssid(raw: &str) -> Result<String, (&'static str, &'static str)> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 5 + MIN_HOTSPOT_SSID_SUFFIX_LEN
        || bytes.len() > 5 + MAX_HOTSPOT_SSID_SUFFIX_LEN
    {
        return Err((
            "invalid_hotspot_ssid",
            "热点名称须为 DOSO- 加 2 至 24 位字母、数字、- 或 _",
        ));
    }
    let sep = bytes[4];
    if !bytes[..4].eq_ignore_ascii_case(b"DOSO") || (sep != b'-' && sep != b'_') {
        return Err(("invalid_hotspot_ssid", "热点名称须以 DOSO- 开头"));
    }
    let suffix = &trimmed[5..];
    if !suffix
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(("invalid_hotspot_ssid", "热点名称仅支持字母、数字、- 和 _"));
    }
    Ok(format!("DOSO{}{}", sep as char, suffix))
}

pub fn validate_hotspot_password(raw: &str) -> Result<String, (&'static str, &'static str)> {
    let bytes = raw.as_bytes();
    if bytes.len() < MIN_HOTSPOT_PASSWORD_LEN || bytes.len() > MAX_HOTSPOT_PASSWORD_LEN {
        return Err(("invalid_hotspot_password", "热点密码须为 8 到 63 位字符"));
    }
    if raw.starts_with(' ') || raw.ends_with(' ') {
        return Err(("invalid_hotspot_password", "热点密码首尾不能包含空格"));
    }
    if !bytes.iter().all(|b| (0x20..=0x7E).contains(b)) {
        return Err((
            "invalid_hotspot_password",
            "热点密码仅支持英文、数字和常用符号",
        ));
    }
    Ok(raw.to_string())
}

fn resolve_target_password(
    req: &HotspotPasswordRequest,
) -> Result<String, (&'static str, &'static str)> {
    if req.reset_to_default {
        return Ok(DEFAULT_HOTSPOT_PASSWORD.to_string());
    }
    match req.password.as_deref() {
        Some(raw) => validate_hotspot_password(raw),
        None => Err(("missing_hotspot_password", "请输入新的热点密码")),
    }
}

fn is_safe_unquoted_env_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'.' | b'_' | b'!' | b'@' | b'%' | b'+' | b',' | b':' | b'/' | b'-'
        )
}

pub(crate) fn format_env_value(raw: &str) -> String {
    if !raw.is_empty() && raw.bytes().all(is_safe_unquoted_env_byte) {
        raw.to_string()
    } else {
        let escaped = raw.replace('\'', "'\\''");
        format!("'{escaped}'")
    }
}

pub(crate) fn parse_env_value(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        let inner = &s[1..s.len() - 1];
        return inner.replace("'\\''", "'");
    }
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    s.to_string()
}

fn read_identity_env(path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(content) = std::fs::read_to_string(path) else {
        return map;
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = parse_env_value(v);
        if !key.is_empty() && !val.is_empty() {
            map.insert(key.to_string(), val);
        }
    }
    map
}

fn persist_hotspot_identity(
    path: &Path,
    ssid: &str,
    psk: &str,
    reset_to_default: bool,
) -> std::io::Result<()> {
    let existing = read_identity_env(path);
    let final_ssid = if !ssid.trim().is_empty() {
        ssid.trim().to_string()
    } else {
        existing
            .get("DOSO_HOTSPOT_SSID")
            .cloned()
            .unwrap_or_default()
    };
    let source = existing
        .get("DOSO_HOTSPOT_IDENTITY_SOURCE")
        .cloned()
        .unwrap_or_else(|| {
            if reset_to_default {
                "default".to_string()
            } else {
                "app-user".to_string()
            }
        });

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("hotspot-identity.env"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);

    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts.open(&tmp_path)?;
    writeln!(file, "DOSO_HOTSPOT_SSID={}", format_env_value(&final_ssid))?;
    if !psk.is_empty() {
        writeln!(file, "DOSO_HOTSPOT_PSK={}", format_env_value(psk))?;
    }
    writeln!(
        file,
        "DOSO_HOTSPOT_IDENTITY_SOURCE={}",
        format_env_value(&source)
    )?;
    file.flush()?;
    file.sync_all()?;
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    }

    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

fn replace_xml_tag_value(
    content: &str,
    open_prefix: &str,
    close_tag: &str,
    replacement: &str,
) -> String {
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(start) = rest.find(open_prefix) {
        out.push_str(&rest[..start]);
        let after_prefix = &rest[start..];
        if let Some(end) = after_prefix.find(close_tag) {
            out.push_str(replacement);
            rest = &after_prefix[end + close_tag.len()..];
        } else {
            out.push_str(after_prefix);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn sync_avahi_service_ssid(path: &Path, new_ssid: &str) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(original) = std::fs::read_to_string(path) else {
        return false;
    };
    let updated = replace_xml_tag_value(
        &original,
        "<name ",
        "</name>",
        &format!("<name replace-wildcards=\"no\">{new_ssid}</name>"),
    );
    let updated = replace_xml_tag_value(
        &updated,
        "<txt-record>name=",
        "</txt-record>",
        &format!("<txt-record>name={new_ssid}</txt-record>"),
    );
    let updated = replace_xml_tag_value(
        &updated,
        "<txt-record>ap=",
        "</txt-record>",
        &format!("<txt-record>ap={new_ssid}</txt-record>"),
    );
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("doso-robot.service"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    if std::fs::write(&tmp_path, updated.as_bytes()).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o644));
    }
    if std::fs::rename(&tmp_path, path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return false;
    }
    #[cfg(target_os = "linux")]
    if path == Path::new(DEFAULT_AVAHI_SERVICE_FILE) {
        let _ = std::process::Command::new("systemctl")
            .args(["reload", "avahi-daemon.service"])
            .status();
    }
    true
}

#[derive(Debug, Default)]
struct HotspotProfileMeta {
    band: Option<String>,
    channel: Option<u16>,
    key_mgmt: Option<String>,
    profile_ip: Option<String>,
}

fn read_hotspot_profile_meta(runner: &dyn NmcliRunner, conn_name: &str) -> HotspotProfileMeta {
    let mut meta = HotspotProfileMeta::default();
    let Ok(out) = runner.run(&[
        "-g",
        "802-11-wireless.band,802-11-wireless.channel,802-11-wireless-security.key-mgmt,ipv4.addresses",
        "con",
        "show",
        "id",
        conn_name,
    ]) else {
        return meta;
    };
    if !out.success {
        return meta;
    }
    let lines: Vec<&str> = out.stdout.lines().collect();
    let raw_band = lines.first().and_then(|s| clean_opt(s));
    let channel = lines
        .get(1)
        .and_then(|s| clean_opt(s))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&c| c > 0);
    meta.channel = channel;
    meta.band = match raw_band
        .as_deref()
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("a") => Some("5G".to_string()),
        Some("bg") => Some("2.4G".to_string()),
        _ => channel.map(|c| {
            if c >= 36 {
                "5G".to_string()
            } else {
                "2.4G".to_string()
            }
        }),
    };
    meta.key_mgmt = lines
        .get(2)
        .and_then(|s| clean_opt(s))
        .map(|s| s.to_ascii_lowercase());
    meta.profile_ip = lines.get(3).and_then(|s| clean_opt(s)).and_then(|cidr| {
        let ip = cidr.split('/').next().unwrap_or("").trim();
        if ip.is_empty() {
            None
        } else {
            Some(ip.to_string())
        }
    });
    meta
}

fn read_hotspot_psk(
    runner: &dyn NmcliRunner,
    conn_name: &str,
    identity_path: &Path,
) -> Option<String> {
    if let Ok(out) = runner.run(&[
        "-s",
        "-g",
        "802-11-wireless-security.psk",
        "con",
        "show",
        "id",
        conn_name,
    ]) && out.success
        && let Some(first) = out.stdout.lines().next()
        && let Some(psk) = clean_opt(first)
    {
        return Some(psk);
    }
    read_identity_env(identity_path).remove("DOSO_HOTSPOT_PSK")
}

pub fn get_hotspot_status(runner: &dyn NmcliRunner) -> HotspotStatusResponse {
    get_hotspot_status_with_identity(runner, &default_identity_path())
}

pub fn get_hotspot_status_with_identity(
    runner: &dyn NmcliRunner,
    identity_path: &Path,
) -> HotspotStatusResponse {
    let plan = detect_interface_plan(runner);
    build_hotspot_status_from_plan(runner, &plan, identity_path)
}

pub(crate) fn build_hotspot_status_from_plan(
    runner: &dyn NmcliRunner,
    plan: &InterfacePlan,
    identity_path: &Path,
) -> HotspotStatusResponse {
    let Some(conn_name) = plan.hotspot_conn_name.clone() else {
        return HotspotStatusResponse {
            available: false,
            active: false,
            mode: plan.mode.to_string(),
            interface: plan.hotspot_iface.clone(),
            connection_name: None,
            ssid: plan.hotspot_ssid.clone(),
            ip_address: None,
            band: None,
            channel: None,
            secured: false,
            using_default_password: false,
            min_password_length: MIN_HOTSPOT_PASSWORD_LEN,
            max_password_length: MAX_HOTSPOT_PASSWORD_LEN,
        };
    };

    let active = plan.hotspot_active;
    let interface = plan.hotspot_iface.clone();
    let cached_prof = plan.saved_profiles.iter().find(|p| p.name == conn_name);

    let meta = if let Some(prof) = cached_prof
        && (prof.band.is_some() || prof.channel.is_some() || prof.key_mgmt.is_some())
    {
        HotspotProfileMeta {
            band: prof.band.clone(),
            channel: prof.channel,
            key_mgmt: prof.key_mgmt.clone(),
            profile_ip: prof.ipv4_address.clone(),
        }
    } else {
        read_hotspot_profile_meta(runner, &conn_name)
    };

    let ip_address = if let Some(cached_ip) = meta
        .profile_ip
        .as_ref()
        .filter(|_| cached_prof.is_some_and(|p| p.ipv4_address.is_some()))
    {
        Some(cached_ip.clone())
    } else {
        let live_ip = interface
            .as_deref()
            .filter(|_| active)
            .and_then(|iface| read_device_ipv4(runner, iface));
        live_ip.or(meta.profile_ip)
    };

    let psk = cached_prof
        .and_then(|p| p.psk.clone())
        .or_else(|| read_hotspot_psk(runner, &conn_name, identity_path));
    let secured = psk.is_some()
        || meta
            .key_mgmt
            .as_deref()
            .is_some_and(|km| km.contains("wpa") || km.contains("sae"));
    let using_default_password = psk.as_deref() == Some(DEFAULT_HOTSPOT_PASSWORD);

    HotspotStatusResponse {
        available: true,
        active,
        mode: plan.mode.to_string(),
        interface,
        connection_name: Some(conn_name),
        ssid: plan.hotspot_ssid.clone(),
        ip_address,
        band: meta.band,
        channel: meta.channel,
        secured,
        using_default_password,
        min_password_length: MIN_HOTSPOT_PASSWORD_LEN,
        max_password_length: MAX_HOTSPOT_PASSWORD_LEN,
    }
}

pub fn update_hotspot_password(
    runner: &dyn NmcliRunner,
    req: &HotspotPasswordRequest,
    reload_delay_ms: u64,
) -> Result<HotspotPasswordUpdateOutcome, (&'static str, &'static str)> {
    update_hotspot_password_with_identity(runner, req, &default_identity_path(), reload_delay_ms)
}

pub fn update_hotspot_password_with_identity(
    runner: &dyn NmcliRunner,
    req: &HotspotPasswordRequest,
    identity_path: &Path,
    reload_delay_ms: u64,
) -> Result<HotspotPasswordUpdateOutcome, (&'static str, &'static str)> {
    let new_password = resolve_target_password(req)?;
    let mut plan = detect_interface_plan(runner);
    let Some(conn_name) = plan.hotspot_conn_name.clone() else {
        return Err(("hotspot_not_configured", "未找到热点配置"));
    };

    // Preserve BCM43569-compatible pure WPA2-CCMP (pmf=disable) when updating PSK.
    let modify_out = runner
        .run(&[
            "con",
            "modify",
            "id",
            &conn_name,
            "802-11-wireless-security.key-mgmt",
            "wpa-psk",
            "802-11-wireless-security.proto",
            "rsn",
            "802-11-wireless-security.pairwise",
            "ccmp",
            "802-11-wireless-security.group",
            "ccmp",
            "802-11-wireless-security.pmf",
            "disable",
            "802-11-wireless-security.psk",
            &new_password,
        ])
        .map_err(|_| ("hotspot_modify_failed", "修改热点密码失败"))?;

    if !modify_out.success {
        return Err(("hotspot_modify_failed", "修改热点密码失败"));
    }

    let ssid_for_env = plan.hotspot_ssid.as_deref().unwrap_or("");
    let identity_persisted = persist_hotspot_identity(
        identity_path,
        ssid_for_env,
        &new_password,
        req.reset_to_default,
    )
    .is_ok();

    if let Some(prof) = plan.saved_profiles.iter_mut().find(|p| p.name == conn_name) {
        prof.psk = Some(new_password.clone());
        prof.key_mgmt = Some("wpa-psk".to_string());
    }
    let using_default_password = new_password == DEFAULT_HOTSPOT_PASSWORD;
    let mut status = build_hotspot_status_from_plan(runner, &plan, identity_path);
    status.secured = true;
    status.using_default_password = using_default_password;

    let reload_connection = if status.active {
        Some(conn_name.clone())
    } else {
        None
    };
    let reload_scheduled = reload_connection.is_some();
    let effective_delay_ms = if reload_scheduled { reload_delay_ms } else { 0 };
    let message = if reload_scheduled {
        "热点密码已更新，热点即将重启"
    } else {
        "热点密码已更新"
    };

    Ok(HotspotPasswordUpdateOutcome {
        response: HotspotPasswordResponse {
            ok: true,
            message: Some(message.to_string()),
            ssid: status.ssid.clone(),
            connection_name: Some(conn_name),
            interface: status.interface.clone(),
            using_default_password,
            identity_persisted,
            reload_scheduled,
            reload_delay_ms: effective_delay_ms,
            status,
        },
        reload_connection,
    })
}

pub fn update_hotspot_ssid(
    runner: &dyn NmcliRunner,
    req: &HotspotSsidRequest,
    reload_delay_ms: u64,
) -> Result<HotspotSsidUpdateOutcome, (&'static str, &'static str)> {
    update_hotspot_ssid_with_paths(
        runner,
        req,
        &default_identity_path(),
        &default_avahi_service_path(),
        reload_delay_ms,
    )
}

pub fn update_hotspot_ssid_with_paths(
    runner: &dyn NmcliRunner,
    req: &HotspotSsidRequest,
    identity_path: &Path,
    avahi_service_path: &Path,
    reload_delay_ms: u64,
) -> Result<HotspotSsidUpdateOutcome, (&'static str, &'static str)> {
    let new_ssid = validate_hotspot_ssid(&req.ssid)?;
    let mut plan = detect_interface_plan(runner);
    let Some(conn_name) = plan.hotspot_conn_name.clone() else {
        return Err(("hotspot_not_configured", "未找到热点配置"));
    };
    if plan
        .saved_profiles
        .iter()
        .any(|p| !p.is_hotspot && p.ssid.eq_ignore_ascii_case(&new_ssid))
    {
        return Err((
            "hotspot_ssid_conflicts_wifi",
            "热点名称不能与已存 Wi-Fi 相同",
        ));
    }

    let previous_ssid = plan.hotspot_ssid.clone();
    let changed = previous_ssid.as_deref() != Some(new_ssid.as_str());
    if changed {
        let modify_out = runner
            .run(&[
                "con",
                "modify",
                "id",
                &conn_name,
                "802-11-wireless.ssid",
                &new_ssid,
            ])
            .map_err(|_| ("hotspot_modify_failed", "修改热点名称失败"))?;
        if !modify_out.success {
            return Err(("hotspot_modify_failed", "修改热点名称失败"));
        }
    }

    let existing_psk = plan
        .saved_profiles
        .iter()
        .find(|p| p.name == conn_name)
        .and_then(|p| p.psk.clone())
        .or_else(|| read_hotspot_psk(runner, &conn_name, identity_path))
        .unwrap_or_default();
    let identity_persisted =
        persist_hotspot_identity(identity_path, &new_ssid, &existing_psk, false).is_ok();
    let avahi_synced = sync_avahi_service_ssid(avahi_service_path, &new_ssid);

    plan.hotspot_ssid = Some(new_ssid.clone());
    if let Some(prof) = plan.saved_profiles.iter_mut().find(|p| p.name == conn_name) {
        prof.ssid = new_ssid.clone();
    }
    let mut status = build_hotspot_status_from_plan(runner, &plan, identity_path);
    status.ssid = Some(new_ssid.clone());

    let reload_connection = if changed && status.active {
        Some(conn_name.clone())
    } else {
        None
    };
    let reload_scheduled = reload_connection.is_some();
    let effective_delay_ms = if reload_scheduled { reload_delay_ms } else { 0 };
    let message = if !changed {
        "热点名称未变化"
    } else if reload_scheduled {
        "热点名称已更新，热点即将重启"
    } else {
        "热点名称已更新"
    };

    Ok(HotspotSsidUpdateOutcome {
        response: HotspotSsidResponse {
            ok: true,
            message: Some(message.to_string()),
            previous_ssid,
            ssid: new_ssid,
            connection_name: Some(conn_name),
            interface: status.interface.clone(),
            identity_persisted,
            avahi_synced,
            reload_scheduled,
            reload_delay_ms: effective_delay_ms,
            status,
        },
        reload_connection,
    })
}

pub fn reload_hotspot_connection(runner: &dyn NmcliRunner, conn_name: &str) -> bool {
    let _ = runner.run(&["con", "down", "id", conn_name]);
    runner
        .run(&["con", "up", "id", conn_name])
        .map(|o| o.success)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wifi::CmdOutput;
    use std::sync::Mutex;

    struct MockHotspotNmcli {
        active: bool,
        ssid: Mutex<String>,
        psk: Mutex<String>,
        extra_sta_ssid: Option<String>,
        commands: Mutex<Vec<Vec<String>>>,
        fail_modify: bool,
    }

    impl MockHotspotNmcli {
        fn new(active: bool, initial_psk: &str) -> Self {
            Self {
                active,
                ssid: Mutex::new("DOSO-K8M4X9".to_string()),
                psk: Mutex::new(initial_psk.to_string()),
                extra_sta_ssid: None,
                commands: Mutex::new(Vec::new()),
                fail_modify: false,
            }
        }
    }

    impl NmcliRunner for MockHotspotNmcli {
        fn run(&self, args: &[&str]) -> std::io::Result<CmdOutput> {
            self.commands
                .lock()
                .unwrap()
                .push(args.iter().map(|s| s.to_string()).collect());
            let ok = |stdout: &str| {
                Ok(CmdOutput {
                    success: true,
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                })
            };

            if args.starts_with(&["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"]) {
                if self.active {
                    return ok(
                        "wlan0:wifi:connected:Office-5G\nwlan1:wifi:connected:DOSO-Hotspot\n",
                    );
                }
                return ok("wlan0:wifi:connected:Office-5G\nwlan1:wifi:disconnected:--\n");
            }
            if args.starts_with(&["-t", "-f", "NAME,TYPE,DEVICE", "con", "show"]) {
                let dev = if self.active { "wlan1" } else { "--" };
                let mut rows = format!(
                    "Office-5G:802-11-wireless:wlan0\nDOSO-Hotspot:802-11-wireless:{dev}\n"
                );
                if let Some(ref extra) = self.extra_sta_ssid {
                    rows.push_str(&format!("{extra}:802-11-wireless:--\n"));
                }
                return ok(&rows);
            }
            if args.starts_with(&[
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "Office-5G",
            ]) {
                return ok("Office-5G\ninfrastructure\nauto\n\n");
            }
            if let Some(ref extra) = self.extra_sta_ssid
                && args.starts_with(&[
                    "-g",
                    "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                    "con",
                    "show",
                    "id",
                    extra.as_str(),
                ])
            {
                return ok(&format!("{extra}\ninfrastructure\nauto\n\n"));
            }
            if args.starts_with(&[
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "DOSO-Hotspot",
            ]) {
                let cur_ssid = self.ssid.lock().unwrap().clone();
                return ok(&format!("{cur_ssid}\nap\nshared\n192.168.50.1/24\n"));
            }
            if args.starts_with(&[
                "-g",
                "802-11-wireless.band,802-11-wireless.channel,802-11-wireless-security.key-mgmt,ipv4.addresses",
                "con",
                "show",
                "id",
                "DOSO-Hotspot",
            ]) {
                return ok("a\n149\nwpa-psk\n192.168.50.1/24\n");
            }
            if args.starts_with(&["-g", "IP4.ADDRESS", "dev", "show", "wlan1"]) {
                return ok("192.168.50.1/24\n");
            }
            if args.starts_with(&[
                "-s",
                "-g",
                "802-11-wireless-security.psk",
                "con",
                "show",
                "id",
                "DOSO-Hotspot",
            ]) {
                let psk = self.psk.lock().unwrap().clone();
                return ok(&format!("{psk}\n"));
            }
            if args.starts_with(&["con", "modify", "id", "DOSO-Hotspot"]) {
                if self.fail_modify {
                    return Ok(CmdOutput {
                        success: false,
                        stdout: String::new(),
                        stderr: "nmcli error".into(),
                    });
                }
                if let Some(pos) = args
                    .iter()
                    .position(|a| *a == "802-11-wireless-security.psk")
                    && let Some(val) = args.get(pos + 1)
                {
                    *self.psk.lock().unwrap() = (*val).to_string();
                }
                if let Some(pos) = args.iter().position(|a| *a == "802-11-wireless.ssid")
                    && let Some(val) = args.get(pos + 1)
                {
                    *self.ssid.lock().unwrap() = (*val).to_string();
                }
                return ok("");
            }
            if args.starts_with(&["con", "up", "id", "DOSO-Hotspot"]) {
                return ok("Connection successfully activated\n");
            }
            ok("")
        }
    }

    #[test]
    fn validates_wpa2_hotspot_passwords() {
        assert!(validate_hotspot_password("short7").is_err());
        assert!(validate_hotspot_password(&"a".repeat(64)).is_err());
        assert!(validate_hotspot_password(" leading8").is_err());
        assert!(validate_hotspot_password("trailing ").is_err());
        assert!(validate_hotspot_password("中文密码12345").is_err());
        assert!(validate_hotspot_password("bad\npass123").is_err());
        assert_eq!(
            validate_hotspot_password("dosorobotics").unwrap(),
            "dosorobotics"
        );
        assert_eq!(
            validate_hotspot_password("MyDog#2026!").unwrap(),
            "MyDog#2026!"
        );
    }

    #[test]
    fn status_reports_metadata_without_exposing_psk() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("hotspot-identity.env");
        let runner = MockHotspotNmcli::new(true, DEFAULT_HOTSPOT_PASSWORD);

        let st = get_hotspot_status_with_identity(&runner, &env_path);
        assert!(st.available);
        assert!(st.active);
        assert_eq!(st.mode, "dual");
        assert_eq!(st.interface.as_deref(), Some("wlan1"));
        assert_eq!(st.connection_name.as_deref(), Some("DOSO-Hotspot"));
        assert_eq!(st.ssid.as_deref(), Some("DOSO-K8M4X9"));
        assert_eq!(st.ip_address.as_deref(), Some("192.168.50.1"));
        assert_eq!(st.band.as_deref(), Some("5G"));
        assert_eq!(st.channel, Some(149));
        assert!(st.secured);
        assert!(st.using_default_password);

        let json_str = serde_json::to_string(&st).unwrap();
        assert!(!json_str.contains(DEFAULT_HOTSPOT_PASSWORD));
    }

    #[test]
    fn update_password_modifies_nm_persists_env_and_schedules_reload() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("hotspot-identity.env");
        std::fs::write(
            &env_path,
            "DOSO_HOTSPOT_SSID=DOSO-K8M4X9\nDOSO_HOTSPOT_PSK=dosorobotics\nDOSO_HOTSPOT_IDENTITY_SOURCE=ota-device-id\n",
        )
        .unwrap();
        let runner = MockHotspotNmcli::new(true, DEFAULT_HOTSPOT_PASSWORD);

        let req = HotspotPasswordRequest {
            password: Some("NewPass2026!".into()),
            reset_to_default: false,
        };
        let outcome = update_hotspot_password_with_identity(&runner, &req, &env_path, 350).unwrap();
        assert!(outcome.response.ok);
        assert!(!outcome.response.using_default_password);
        assert!(outcome.response.identity_persisted);
        assert!(outcome.response.reload_scheduled);
        assert_eq!(outcome.response.reload_delay_ms, 350);
        assert_eq!(outcome.reload_connection.as_deref(), Some("DOSO-Hotspot"));
        assert!(!outcome.response.status.using_default_password);

        let saved = std::fs::read_to_string(&env_path).unwrap();
        assert!(saved.contains("DOSO_HOTSPOT_SSID=DOSO-K8M4X9\n"));
        assert!(saved.contains("DOSO_HOTSPOT_PSK=NewPass2026!\n"));
        assert!(saved.contains("DOSO_HOTSPOT_IDENTITY_SOURCE=ota-device-id\n"));

        // Verify pure WPA2-CCMP / pmf=disable flags were preserved in nmcli con modify.
        let cmds = runner.commands.lock().unwrap();
        let mod_cmd = cmds
            .iter()
            .find(|c| c.starts_with(&["con".to_string(), "modify".to_string()]))
            .expect("expected nmcli con modify");
        assert!(mod_cmd.contains(&"802-11-wireless-security.pmf".to_string()));
        assert!(mod_cmd.contains(&"disable".to_string()));
        assert!(mod_cmd.contains(&"ccmp".to_string()));
        assert!(mod_cmd.contains(&"NewPass2026!".to_string()));

        // Reload helper invokes `nmcli con down` before `nmcli con up id DOSO-Hotspot`.
        let pre_reload_count = cmds.len();
        drop(cmds);
        assert!(reload_hotspot_connection(&runner, "DOSO-Hotspot"));
        let cmds_after = runner.commands.lock().unwrap();
        assert_eq!(
            cmds_after[pre_reload_count],
            vec!["con", "down", "id", "DOSO-Hotspot"]
        );
        assert_eq!(
            cmds_after[pre_reload_count + 1],
            vec!["con", "up", "id", "DOSO-Hotspot"]
        );
    }

    #[test]
    fn hostile_password_with_quotes_and_subshell_is_safely_quoted_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("hotspot-identity.env");
        std::fs::write(
            &env_path,
            "DOSO_HOTSPOT_SSID=DOSO-K8M4X9\nDOSO_HOTSPOT_PSK=dosorobotics\nDOSO_HOTSPOT_IDENTITY_SOURCE=ota-device-id\n",
        )
        .unwrap();
        let runner = MockHotspotNmcli::new(true, DEFAULT_HOTSPOT_PASSWORD);
        let hostile_pw = r#"a'b$(reboot)#c "d""#;

        let req = HotspotPasswordRequest {
            password: Some(hostile_pw.into()),
            reset_to_default: false,
        };
        let outcome = update_hotspot_password_with_identity(&runner, &req, &env_path, 350).unwrap();
        assert!(outcome.response.ok);

        let raw_file = std::fs::read_to_string(&env_path).unwrap();
        assert!(
            raw_file.contains("DOSO_HOTSPOT_PSK='a'\\''b$(reboot)#c \"d\"'\n"),
            "unexpected env file format: {raw_file}"
        );
        let parsed = read_identity_env(&env_path);
        assert_eq!(
            parsed.get("DOSO_HOTSPOT_PSK").map(String::as_str),
            Some(hostile_pw)
        );
        assert_eq!(
            parsed
                .get("DOSO_HOTSPOT_IDENTITY_SOURCE")
                .map(String::as_str),
            Some("ota-device-id")
        );
    }

    #[test]
    fn reset_to_default_works_when_hotspot_inactive_without_reload() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("hotspot-identity.env");
        let runner = MockHotspotNmcli::new(false, "CustomPass99");

        let req = HotspotPasswordRequest {
            password: None,
            reset_to_default: true,
        };
        let outcome = update_hotspot_password_with_identity(&runner, &req, &env_path, 350).unwrap();
        assert!(outcome.response.ok);
        assert!(outcome.response.using_default_password);
        assert!(!outcome.response.reload_scheduled);
        assert_eq!(outcome.response.reload_delay_ms, 0);
        assert!(outcome.reload_connection.is_none());

        let saved = std::fs::read_to_string(&env_path).unwrap();
        assert!(saved.contains("DOSO_HOTSPOT_PSK=dosorobotics\n"));
    }

    #[test]
    fn validates_and_renames_hotspot_ssid_persists_env_syncs_avahi_and_blocks_conflicts() {
        assert!(validate_hotspot_ssid("dosorobotics").is_err());
        assert!(validate_hotspot_ssid("Office-5G").is_err());
        assert!(validate_hotspot_ssid("DOSO-1").is_err());
        assert!(validate_hotspot_ssid("DOSO-bad space").is_err());
        assert!(validate_hotspot_ssid("DOSO-中文").is_err());
        assert_eq!(validate_hotspot_ssid("doso-Dog01").unwrap(), "DOSO-Dog01");
        assert_eq!(validate_hotspot_ssid("DOSO_02").unwrap(), "DOSO_02");

        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("hotspot-identity.env");
        let avahi_path = dir.path().join("doso-robot.service");
        std::fs::write(
            &avahi_path,
            "<service-group>\n  <name replace-wildcards=\"no\">DOSO-K8M4X9</name>\n  <txt-record>name=DOSO-K8M4X9</txt-record>\n  <txt-record>ap=DOSO-K8M4X9</txt-record>\n</service-group>\n",
        )
        .unwrap();

        let mut runner = MockHotspotNmcli::new(true, "CustomPsk26");
        runner.extra_sta_ssid = Some("DOSO-TAKEN".to_string());

        // Rejects SSID colliding with an existing saved STA Wi-Fi profile (case-insensitive).
        let conflict = update_hotspot_ssid_with_paths(
            &runner,
            &HotspotSsidRequest {
                ssid: "doso-taken".into(),
            },
            &env_path,
            &avahi_path,
            350,
        );
        assert_eq!(conflict.unwrap_err().0, "hotspot_ssid_conflicts_wifi");

        // Valid rename updates NetworkManager, preserves PSK in identity env, syncs Avahi, and schedules reload.
        let outcome = update_hotspot_ssid_with_paths(
            &runner,
            &HotspotSsidRequest {
                ssid: "doso-Alpha01".into(),
            },
            &env_path,
            &avahi_path,
            350,
        )
        .unwrap();
        assert!(outcome.response.ok);
        assert_eq!(
            outcome.response.previous_ssid.as_deref(),
            Some("DOSO-K8M4X9")
        );
        assert_eq!(outcome.response.ssid, "DOSO-Alpha01");
        assert!(outcome.response.identity_persisted);
        assert!(outcome.response.avahi_synced);
        assert!(outcome.response.reload_scheduled);
        assert_eq!(outcome.reload_connection.as_deref(), Some("DOSO-Hotspot"));

        let saved_env = std::fs::read_to_string(&env_path).unwrap();
        assert!(saved_env.contains("DOSO_HOTSPOT_SSID=DOSO-Alpha01\n"));
        assert!(saved_env.contains("DOSO_HOTSPOT_PSK=CustomPsk26\n"));

        let saved_avahi = std::fs::read_to_string(&avahi_path).unwrap();
        assert!(saved_avahi.contains("<name replace-wildcards=\"no\">DOSO-Alpha01</name>"));
        assert!(saved_avahi.contains("<txt-record>name=DOSO-Alpha01</txt-record>"));
        assert!(saved_avahi.contains("<txt-record>ap=DOSO-Alpha01</txt-record>"));

        // Renaming to the same SSID is a clean no-op without restarting AP.
        let noop = update_hotspot_ssid_with_paths(
            &runner,
            &HotspotSsidRequest {
                ssid: "DOSO-Alpha01".into(),
            },
            &env_path,
            &avahi_path,
            350,
        )
        .unwrap();
        assert!(noop.response.ok);
        assert!(!noop.response.reload_scheduled);
        assert!(noop.reload_connection.is_none());
    }
}
