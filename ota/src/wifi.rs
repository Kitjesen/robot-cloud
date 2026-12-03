use std::collections::HashMap;
use std::process::Command;

use serde::{Deserialize, Serialize};

const MAX_SSID_BYTES: usize = 64;
const MAX_PASSWORD_BYTES: usize = 128;
const MAX_SCAN_RESULTS: usize = 30;
const CONNECT_WAIT_SECS: &str = "20";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub trait NmcliRunner: Send + Sync {
    fn run(&self, args: &[&str]) -> std::io::Result<CmdOutput>;
}

#[derive(Debug, Default, Clone)]
pub struct SystemNmcliRunner;

impl NmcliRunner for SystemNmcliRunner {
    fn run(&self, args: &[&str]) -> std::io::Result<CmdOutput> {
        let out = Command::new("nmcli").args(args).output()?;
        Ok(CmdOutput {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WifiNetworkEntry {
    pub ssid: String,
    pub signal_percent: u8,
    pub security: String,
    pub secured: bool,
    pub in_use: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub band: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WifiStatusResponse {
    /// `"dual"` (hotspot + external STA coexist), `"single"` (single Wi-Fi NIC), or `"none"`.
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotspot_interface: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotspot_ssid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_interface: Option<String>,
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<String>,
    pub saved_ssids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WifiScanResponse {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_interface: Option<String>,
    pub networks: Vec<WifiNetworkEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WifiConnectRequest {
    pub ssid: String,
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WifiConnectResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub rolled_back_to_hotspot: bool,
    pub status: WifiStatusResponse,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WifiForgetRequest {
    pub ssid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WifiForgetResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub status: WifiStatusResponse,
}

#[derive(Debug, Clone)]
struct WifiDeviceRow {
    device: String,
    state: String,
    connection: Option<String>,
}

#[derive(Debug, Clone)]
struct SavedWifiProfile {
    name: String,
    ssid: String,
    is_hotspot: bool,
}

#[derive(Debug, Clone)]
struct InterfacePlan {
    mode: &'static str,
    hotspot_iface: Option<String>,
    hotspot_conn_name: Option<String>,
    hotspot_ssid: Option<String>,
    client_iface: Option<String>,
    client_conn_name: Option<String>,
    client_connected: bool,
    saved_profiles: Vec<SavedWifiProfile>,
}

/// Split a single `nmcli -t` line respecting `\\:` and `\\\\` escapes.
pub fn split_nmcli_terse_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                cur.push(next);
            } else {
                cur.push('\\');
            }
        } else if ch == ':' {
            fields.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    fields.push(cur);
    fields
}

fn clean_opt(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t == "--" {
        None
    } else {
        Some(t.to_string())
    }
}

fn validate_ssid(raw: &str) -> Result<String, (&'static str, &'static str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(("invalid_ssid", "Wi-Fi 名称不能为空"));
    }
    if trimmed.len() > MAX_SSID_BYTES
        || trimmed.chars().any(|c| c == '\0' || c == '\r' || c == '\n')
    {
        return Err(("invalid_ssid", "Wi-Fi 名称格式无效"));
    }
    Ok(trimmed.to_string())
}

fn validate_password(raw: Option<&str>) -> Result<Option<String>, (&'static str, &'static str)> {
    let Some(pw) = raw else {
        return Ok(None);
    };
    if pw.is_empty() {
        return Ok(None);
    }
    if pw.len() > MAX_PASSWORD_BYTES || pw.chars().any(|c| c == '\0' || c == '\r' || c == '\n') {
        return Err(("invalid_password", "Wi-Fi 密码格式无效"));
    }
    Ok(Some(pw.to_string()))
}

fn parse_wifi_devices(stdout: &str) -> Vec<WifiDeviceRow> {
    let mut rows = Vec::new();
    for line in stdout.lines() {
        let fields = split_nmcli_terse_fields(line);
        if fields.len() < 4 {
            continue;
        }
        if fields[1].trim() != "wifi" {
            continue;
        }
        let device = fields[0].trim().to_string();
        if device.is_empty() {
            continue;
        }
        rows.push(WifiDeviceRow {
            device,
            state: fields[2].trim().to_ascii_lowercase(),
            connection: clean_opt(&fields[3]),
        });
    }
    rows
}

fn inspect_connection_profile(
    runner: &dyn NmcliRunner,
    conn_name: &str,
) -> Option<SavedWifiProfile> {
    let out = runner
        .run(&[
            "-g",
            "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
            "con",
            "show",
            "id",
            conn_name,
        ])
        .ok()?;
    if !out.success {
        return None;
    }
    let lines: Vec<&str> = out.stdout.lines().collect();
    let ssid = lines
        .first()
        .and_then(|s| clean_opt(s))
        .unwrap_or_else(|| conn_name.to_string());
    let mode = lines
        .get(1)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let ipv4_method = lines
        .get(2)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let ipv4_addrs = lines.get(3).map(|s| s.trim()).unwrap_or_default();
    let is_hotspot = mode == "ap"
        || ipv4_method == "shared"
        || ipv4_addrs.contains("192.168.50.1")
        || conn_name.to_ascii_lowercase().contains("hotspot");
    Some(SavedWifiProfile {
        name: conn_name.to_string(),
        ssid,
        is_hotspot,
    })
}

fn list_saved_wifi_profiles(runner: &dyn NmcliRunner) -> Vec<SavedWifiProfile> {
    let Ok(out) = runner.run(&["-t", "-f", "NAME,TYPE,DEVICE", "con", "show"]) else {
        return Vec::new();
    };
    if !out.success {
        return Vec::new();
    }
    let mut profiles = Vec::new();
    for line in out.stdout.lines() {
        let fields = split_nmcli_terse_fields(line);
        if fields.len() < 3 {
            continue;
        }
        let kind = fields[1].trim();
        if kind != "802-11-wireless" && kind != "wifi" {
            continue;
        }
        let name = fields[0].trim();
        if name.is_empty() {
            continue;
        }
        if let Some(prof) = inspect_connection_profile(runner, name) {
            profiles.push(prof);
        }
    }
    profiles
}

fn detect_interface_plan(runner: &dyn NmcliRunner) -> InterfacePlan {
    let devices = runner
        .run(&["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"])
        .ok()
        .filter(|o| o.success)
        .map(|o| parse_wifi_devices(&o.stdout))
        .unwrap_or_default();
    let saved_profiles = list_saved_wifi_profiles(runner);

    if devices.is_empty() {
        return InterfacePlan {
            mode: "none",
            hotspot_iface: None,
            hotspot_conn_name: None,
            hotspot_ssid: None,
            client_iface: None,
            client_conn_name: None,
            client_connected: false,
            saved_profiles,
        };
    }

    let env_ap = std::env::var("DOSO_WIFI_AP_IFACE")
        .ok()
        .and_then(|s| clean_opt(&s));
    let env_sta = std::env::var("DOSO_WIFI_STA_IFACE")
        .ok()
        .and_then(|s| clean_opt(&s));

    // Find which device currently hosts the robot AP hotspot (if any).
    let active_hotspot = devices.iter().find_map(|dev| {
        if let Some(ref forced_ap) = env_ap
            && &dev.device != forced_ap
        {
            return None;
        }
        let conn = dev.connection.as_deref()?;
        let prof = saved_profiles
            .iter()
            .find(|p| p.name == conn && p.is_hotspot)?;
        Some((dev.device.clone(), prof.name.clone(), prof.ssid.clone()))
    });

    if devices.len() == 1 {
        let dev = &devices[0];
        let (hs_iface, hs_conn, hs_ssid, client_conn, client_connected) =
            if let Some((iface, conn, ssid)) = active_hotspot {
                (Some(iface), Some(conn), Some(ssid), None, false)
            } else {
                let fallback_hs = saved_profiles.iter().find(|p| p.is_hotspot);
                (
                    None,
                    fallback_hs.map(|p| p.name.clone()),
                    fallback_hs.map(|p| p.ssid.clone()),
                    dev.connection.clone(),
                    dev.state == "connected" && dev.connection.is_some(),
                )
            };
        return InterfacePlan {
            mode: "single",
            hotspot_iface: hs_iface,
            hotspot_conn_name: hs_conn,
            hotspot_ssid: hs_ssid,
            client_iface: Some(dev.device.clone()),
            client_conn_name: client_conn,
            client_connected,
            saved_profiles,
        };
    }

    // Dual-NIC (or multi-NIC): pick dedicated hotspot NIC vs dedicated external STA NIC.
    let (hotspot_iface, hotspot_conn_name, hotspot_ssid) =
        if let Some((iface, conn, ssid)) = active_hotspot {
            (Some(iface), Some(conn), Some(ssid))
        } else if let Some(forced_ap) = env_ap.filter(|n| devices.iter().any(|d| &d.device == n)) {
            let prof = saved_profiles.iter().find(|p| p.is_hotspot);
            (
                Some(forced_ap),
                prof.map(|p| p.name.clone()),
                prof.map(|p| p.ssid.clone()),
            )
        } else {
            // Default dual-NIC convention: wlan1 is AP if present, otherwise second wifi NIC.
            let ap_dev = devices
                .iter()
                .find(|d| d.device == "wlan1")
                .or_else(|| devices.last())
                .unwrap();
            let prof = ap_dev
                .connection
                .as_deref()
                .and_then(|c| saved_profiles.iter().find(|p| p.name == c))
                .or_else(|| saved_profiles.iter().find(|p| p.is_hotspot));
            (
                Some(ap_dev.device.clone()),
                prof.map(|p| p.name.clone()),
                prof.map(|p| p.ssid.clone()),
            )
        };

    let client_dev = env_sta
        .as_deref()
        .and_then(|forced| {
            devices
                .iter()
                .find(|d| d.device == forced && Some(d.device.as_str()) != hotspot_iface.as_deref())
        })
        .or_else(|| {
            devices
                .iter()
                .find(|d| Some(d.device.as_str()) != hotspot_iface.as_deref())
        });

    let (client_iface, client_conn_name, client_connected) = match client_dev {
        Some(dev) => {
            let is_hs_conn = dev
                .connection
                .as_deref()
                .is_some_and(|c| saved_profiles.iter().any(|p| p.name == c && p.is_hotspot));
            let conn = if is_hs_conn {
                None
            } else {
                dev.connection.clone()
            };
            (
                Some(dev.device.clone()),
                conn.clone(),
                dev.state == "connected" && conn.is_some(),
            )
        }
        None => (None, None, false),
    };

    InterfacePlan {
        mode: "dual",
        hotspot_iface,
        hotspot_conn_name,
        hotspot_ssid,
        client_iface,
        client_conn_name,
        client_connected,
        saved_profiles,
    }
}

fn read_device_ipv4(runner: &dyn NmcliRunner, iface: &str) -> Option<String> {
    let out = runner
        .run(&["-g", "IP4.ADDRESS", "dev", "show", iface])
        .ok()?;
    if !out.success {
        return None;
    }
    for line in out.stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ip = trimmed.split('/').next().unwrap_or("").trim();
        if !ip.is_empty() && ip != "127.0.0.1" {
            return Some(ip.to_string());
        }
    }
    None
}

fn parse_scan_lines(stdout: &str, hotspot_ssid: Option<&str>) -> Vec<WifiNetworkEntry> {
    let mut by_ssid: HashMap<String, WifiNetworkEntry> = HashMap::new();
    for line in stdout.lines() {
        let fields = split_nmcli_terse_fields(line);
        if fields.len() < 4 {
            continue;
        }
        let in_use = fields[0].trim() == "*";
        let ssid = fields[1].trim().to_string();
        if ssid.is_empty() {
            continue;
        }
        if hotspot_ssid.is_some_and(|hs| hs == ssid) {
            continue;
        }
        let signal = fields[2].trim().parse::<u8>().unwrap_or(0).min(100);
        let raw_sec = fields[3].trim();
        let security = if raw_sec.is_empty() || raw_sec == "--" {
            String::new()
        } else {
            raw_sec.to_string()
        };
        let secured = !security.is_empty();
        let band = fields.get(4).and_then(|freq| {
            let mhz: u32 = freq
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            if mhz >= 4900 {
                Some("5G".to_string())
            } else if mhz >= 2400 {
                Some("2.4G".to_string())
            } else {
                None
            }
        });

        match by_ssid.get_mut(&ssid) {
            Some(existing) => {
                if in_use {
                    existing.in_use = true;
                }
                if signal > existing.signal_percent {
                    existing.signal_percent = signal;
                    if existing.band.is_none() || band.as_deref() == Some("5G") {
                        existing.band = band;
                    }
                }
                if !existing.secured && secured {
                    existing.secured = true;
                    existing.security = security;
                }
            }
            None => {
                by_ssid.insert(
                    ssid.clone(),
                    WifiNetworkEntry {
                        ssid,
                        signal_percent: signal,
                        security,
                        secured,
                        in_use,
                        band,
                    },
                );
            }
        }
    }

    let mut list: Vec<WifiNetworkEntry> = by_ssid.into_values().collect();
    list.sort_by(|a, b| {
        b.in_use
            .cmp(&a.in_use)
            .then_with(|| b.signal_percent.cmp(&a.signal_percent))
            .then_with(|| a.ssid.cmp(&b.ssid))
    });
    list.truncate(MAX_SCAN_RESULTS);
    list
}

fn read_active_wifi_signal(
    runner: &dyn NmcliRunner,
    iface: &str,
    target_ssid: &str,
) -> (Option<u8>, Option<String>) {
    let Ok(out) = runner.run(&[
        "-t",
        "-f",
        "IN-USE,SSID,SIGNAL,SECURITY",
        "dev",
        "wifi",
        "list",
        "--rescan",
        "no",
        "ifname",
        iface,
    ]) else {
        return (None, None);
    };
    if !out.success {
        return (None, None);
    }
    for line in out.stdout.lines() {
        let fields = split_nmcli_terse_fields(line);
        if fields.len() < 4 {
            continue;
        }
        if fields[0].trim() == "*" || fields[1].trim() == target_ssid {
            let sig = fields[2].trim().parse::<u8>().ok().map(|v| v.min(100));
            let sec = clean_opt(&fields[3]);
            return (sig, sec);
        }
    }
    (None, None)
}

fn build_status_from_plan(runner: &dyn NmcliRunner, plan: &InterfacePlan) -> WifiStatusResponse {
    let active_ssid = if plan.client_connected {
        plan.client_conn_name.as_deref().map(|conn| {
            plan.saved_profiles
                .iter()
                .find(|p| p.name == conn)
                .map(|p| p.ssid.clone())
                .unwrap_or_else(|| conn.to_string())
        })
    } else {
        None
    };

    let ip_address = if plan.client_connected {
        plan.client_iface
            .as_deref()
            .and_then(|iface| read_device_ipv4(runner, iface))
    } else {
        None
    };

    let (signal_percent, security) = match (plan.client_iface.as_deref(), active_ssid.as_deref()) {
        (Some(iface), Some(ssid)) => read_active_wifi_signal(runner, iface, ssid),
        _ => (None, None),
    };

    let mut saved_ssids: Vec<String> = plan
        .saved_profiles
        .iter()
        .filter(|p| !p.is_hotspot)
        .map(|p| p.ssid.clone())
        .collect();
    saved_ssids.sort();
    saved_ssids.dedup();

    WifiStatusResponse {
        mode: plan.mode.to_string(),
        hotspot_interface: plan.hotspot_iface.clone(),
        hotspot_ssid: plan.hotspot_ssid.clone(),
        client_interface: plan.client_iface.clone(),
        connected: plan.client_connected,
        ssid: active_ssid,
        ip_address,
        signal_percent,
        security,
        saved_ssids,
    }
}

pub fn get_wifi_status(runner: &dyn NmcliRunner) -> WifiStatusResponse {
    let plan = detect_interface_plan(runner);
    build_status_from_plan(runner, &plan)
}

pub fn scan_wifi_networks(runner: &dyn NmcliRunner) -> WifiScanResponse {
    let plan = detect_interface_plan(runner);
    let Some(ref iface) = plan.client_iface else {
        return WifiScanResponse {
            mode: plan.mode.to_string(),
            client_interface: None,
            networks: Vec::new(),
        };
    };

    let out = runner
        .run(&[
            "-t",
            "-f",
            "IN-USE,SSID,SIGNAL,SECURITY,FREQ",
            "dev",
            "wifi",
            "list",
            "--rescan",
            "yes",
            "ifname",
            iface,
        ])
        .ok()
        .filter(|o| o.success)
        .or_else(|| {
            runner
                .run(&[
                    "-t",
                    "-f",
                    "IN-USE,SSID,SIGNAL,SECURITY,FREQ",
                    "dev",
                    "wifi",
                    "list",
                    "--rescan",
                    "no",
                    "ifname",
                    iface,
                ])
                .ok()
                .filter(|o| o.success)
        });

    let networks = out
        .map(|o| parse_scan_lines(&o.stdout, plan.hotspot_ssid.as_deref()))
        .unwrap_or_default();

    WifiScanResponse {
        mode: plan.mode.to_string(),
        client_interface: Some(iface.clone()),
        networks,
    }
}

fn classify_nmcli_error(stderr: &str, stdout: &str) -> (&'static str, &'static str) {
    let combined = format!("{stderr} {stdout}").to_ascii_lowercase();
    if combined.contains("secrets were required")
        || combined.contains("not provided")
        || combined.contains("psk")
        || combined.contains("wrong password")
        || combined.contains("802-11-wireless-security")
        || combined.contains("auth")
    {
        ("auth_failed", "密码错误")
    } else if combined.contains("no network with ssid") || combined.contains("not found") {
        ("not_found", "未找到该网络")
    } else if combined.contains("timeout") || combined.contains("timed out") {
        ("timeout", "连接超时")
    } else {
        ("connect_failed", "连接失败")
    }
}

fn connect_via_staged_profile(
    runner: &dyn NmcliRunner,
    client_iface: &str,
    ssid: &str,
    password: Option<&str>,
    hidden: bool,
    stale_profiles: &[SavedWifiProfile],
) -> std::io::Result<CmdOutput> {
    let tmp_name = format!(
        "doso-sta-try-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let mut add_args: Vec<&str> = vec![
        "con",
        "add",
        "type",
        "wifi",
        "ifname",
        client_iface,
        "con-name",
        &tmp_name,
        "ssid",
        ssid,
    ];
    if hidden {
        add_args.extend(["802-11-wireless.hidden", "yes"]);
    }
    if let Some(pw) = password {
        add_args.extend(["wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", pw]);
    }
    let add_out = runner.run(&add_args)?;
    if !add_out.success {
        return Ok(add_out);
    }

    let up_out = runner.run(&[
        "--wait",
        CONNECT_WAIT_SECS,
        "con",
        "up",
        "id",
        &tmp_name,
        "ifname",
        client_iface,
    ]);
    match up_out {
        Ok(out) if out.success => {
            for prof in stale_profiles {
                let _ = runner.run(&["con", "delete", "id", &prof.name]);
            }
            let _ = runner.run(&["con", "modify", "id", &tmp_name, "connection.id", ssid]);
            Ok(out)
        }
        other => {
            let _ = runner.run(&["con", "delete", "id", &tmp_name]);
            other
        }
    }
}

pub fn connect_wifi(
    runner: &dyn NmcliRunner,
    req: &WifiConnectRequest,
) -> Result<WifiConnectResponse, (&'static str, &'static str)> {
    let ssid = validate_ssid(&req.ssid)?;
    let password = validate_password(req.password.as_deref())?;
    let plan = detect_interface_plan(runner);
    let Some(ref client_iface) = plan.client_iface else {
        return Err(("no_wifi_interface", "未检测到无线网卡"));
    };
    if plan.hotspot_ssid.as_deref() == Some(ssid.as_str()) {
        return Err(("cannot_connect_self_hotspot", "不能连接机器狗自身热点"));
    }

    let was_single_hotspot = plan.mode == "single" && plan.hotspot_iface.is_some();
    let prev_hotspot_conn = plan.hotspot_conn_name.clone();
    let existing_same_ssid: Vec<SavedWifiProfile> = plan
        .saved_profiles
        .iter()
        .filter(|p| !p.is_hotspot && p.ssid == ssid)
        .cloned()
        .collect();

    // Refresh scan cache before connecting on STA-capable interfaces so newly appearing SSIDs are discoverable.
    if !was_single_hotspot {
        let _ = runner.run(&["dev", "wifi", "rescan", "ifname", client_iface]);
    }

    let result = if was_single_hotspot {
        // Single-NIC in AP mode has an empty/stale STA scan cache; use a staged profile directly so NM switches AP -> STA cleanly.
        connect_via_staged_profile(
            runner,
            client_iface,
            &ssid,
            password.as_deref(),
            true,
            &existing_same_ssid,
        )
    } else if let Some(ref pw) = password {
        if !existing_same_ssid.is_empty() {
            // Never delete a previously working profile before verifying the new credentials.
            connect_via_staged_profile(
                runner,
                client_iface,
                &ssid,
                Some(pw.as_str()),
                false,
                &existing_same_ssid,
            )
        } else {
            let direct = runner.run(&[
                "--wait",
                CONNECT_WAIT_SECS,
                "dev",
                "wifi",
                "connect",
                &ssid,
                "password",
                pw,
                "ifname",
                client_iface,
            ]);
            match direct {
                Ok(out)
                    if !out.success
                        && classify_nmcli_error(&out.stderr, &out.stdout).0 == "not_found" =>
                {
                    // Support hidden SSIDs or scan-cache misses via explicit staged profile.
                    connect_via_staged_profile(
                        runner,
                        client_iface,
                        &ssid,
                        Some(pw.as_str()),
                        true,
                        &existing_same_ssid,
                    )
                }
                other => other,
            }
        }
    } else if let Some(saved) = existing_same_ssid.first() {
        runner.run(&[
            "--wait",
            CONNECT_WAIT_SECS,
            "con",
            "up",
            "id",
            &saved.name,
            "ifname",
            client_iface,
        ])
    } else {
        let direct = runner.run(&[
            "--wait",
            CONNECT_WAIT_SECS,
            "dev",
            "wifi",
            "connect",
            &ssid,
            "ifname",
            client_iface,
        ]);
        match direct {
            Ok(out)
                if !out.success
                    && classify_nmcli_error(&out.stderr, &out.stdout).0 == "not_found" =>
            {
                connect_via_staged_profile(
                    runner,
                    client_iface,
                    &ssid,
                    None,
                    true,
                    &existing_same_ssid,
                )
            }
            other => other,
        }
    };

    match result {
        Ok(out) if out.success => {
            let status = get_wifi_status(runner);
            Ok(WifiConnectResponse {
                ok: true,
                error_code: None,
                message: None,
                rolled_back_to_hotspot: false,
                status,
            })
        }
        Ok(out) => {
            let (code, msg) = classify_nmcli_error(&out.stderr, &out.stdout);
            let mut rolled_back = false;
            if was_single_hotspot
                && let Some(ref hs_conn) = prev_hotspot_conn
                && runner
                    .run(&["con", "up", "id", hs_conn])
                    .is_ok_and(|r| r.success)
            {
                rolled_back = true;
            }
            let status = get_wifi_status(runner);
            Ok(WifiConnectResponse {
                ok: false,
                error_code: Some(code.to_string()),
                message: Some(msg.to_string()),
                rolled_back_to_hotspot: rolled_back,
                status,
            })
        }
        Err(_) => {
            let mut rolled_back = false;
            if was_single_hotspot
                && let Some(ref hs_conn) = prev_hotspot_conn
                && runner
                    .run(&["con", "up", "id", hs_conn])
                    .is_ok_and(|r| r.success)
            {
                rolled_back = true;
            }
            let status = get_wifi_status(runner);
            Ok(WifiConnectResponse {
                ok: false,
                error_code: Some("nmcli_unavailable".to_string()),
                message: Some("网络服务不可用".to_string()),
                rolled_back_to_hotspot: rolled_back,
                status,
            })
        }
    }
}

pub fn forget_wifi(
    runner: &dyn NmcliRunner,
    req: &WifiForgetRequest,
) -> Result<WifiForgetResponse, (&'static str, &'static str)> {
    let ssid = validate_ssid(&req.ssid)?;
    let plan = detect_interface_plan(runner);
    if plan.hotspot_ssid.as_deref() == Some(ssid.as_str())
        || plan
            .saved_profiles
            .iter()
            .any(|p| p.is_hotspot && (p.ssid == ssid || p.name == ssid))
    {
        return Err(("cannot_forget_hotspot", "不能删除机器狗热点配置"));
    }

    let targets: Vec<&SavedWifiProfile> = plan
        .saved_profiles
        .iter()
        .filter(|p| !p.is_hotspot && (p.ssid == ssid || p.name == ssid))
        .collect();
    if targets.is_empty() {
        return Ok(WifiForgetResponse {
            ok: false,
            error_code: Some("not_found".to_string()),
            message: Some("未找到该网络配置".to_string()),
            status: build_status_from_plan(runner, &plan),
        });
    }

    let mut deleted_any = false;
    for prof in targets {
        if runner
            .run(&["con", "delete", "id", &prof.name])
            .is_ok_and(|r| r.success)
        {
            deleted_any = true;
        }
    }
    let status = get_wifi_status(runner);
    Ok(WifiForgetResponse {
        ok: deleted_any,
        error_code: if deleted_any {
            None
        } else {
            Some("delete_failed".to_string())
        },
        message: if deleted_any {
            None
        } else {
            Some("移除网络失败".to_string())
        },
        status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    type NmcliResponder = Box<dyn Fn(&[&str]) -> std::io::Result<CmdOutput> + Send + Sync>;

    struct FakeNmcli {
        calls: Mutex<Vec<Vec<String>>>,
        responder: NmcliResponder,
    }

    impl FakeNmcli {
        fn new(f: impl Fn(&[&str]) -> std::io::Result<CmdOutput> + Send + Sync + 'static) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                responder: Box::new(f),
            }
        }
        fn recorded(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl NmcliRunner for FakeNmcli {
        fn run(&self, args: &[&str]) -> std::io::Result<CmdOutput> {
            self.calls
                .lock()
                .unwrap()
                .push(args.iter().map(|s| s.to_string()).collect());
            (self.responder)(args)
        }
    }

    fn ok(stdout: &str) -> std::io::Result<CmdOutput> {
        Ok(CmdOutput {
            success: true,
            stdout: stdout.to_string(),
            stderr: String::new(),
        })
    }

    #[test]
    fn dual_nic_keeps_hotspot_untouched_and_connects_client_interface() {
        let connected_office = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let connected_ref = connected_office.clone();

        let nmcli = FakeNmcli::new(move |args| match args {
            ["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"] => {
                if connected_ref.load(std::sync::atomic::Ordering::SeqCst) {
                    ok(
                        "wlan0:wifi:connected:Office-5G\nwlan1:wifi:connected:dog-hotspot\neth0:ethernet:unavailable:--\n",
                    )
                } else {
                    ok(
                        "wlan0:wifi:disconnected:--\nwlan1:wifi:connected:dog-hotspot\neth0:ethernet:unavailable:--\n",
                    )
                }
            }
            ["-t", "-f", "NAME,TYPE,DEVICE", "con", "show"] => {
                ok("dog-hotspot:802-11-wireless:wlan1\nOffice-5G:802-11-wireless:wlan0\n")
            }
            [
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "dog-hotspot",
            ] => ok("DOSO-THUNDER03\nap\nshared\n192.168.50.1/24\n"),
            [
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "Office-5G",
            ] => ok("Office-5G\ninfrastructure\nauto\n\n"),
            [
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY,FREQ",
                "dev",
                "wifi",
                "list",
                "--rescan",
                "yes",
                "ifname",
                "wlan0",
            ] => ok(
                " :DOSO-THUNDER03:99:WPA2:2412 MHz\n :Office-5G:82:WPA2:5180 MHz\n :Office-5G:64:WPA2:2437 MHz\n :Guest\\:Cafe:55:--:2462 MHz\n",
            ),
            ["dev", "wifi", "rescan", "ifname", "wlan0"] => ok(""),
            [
                "con",
                "add",
                "type",
                "wifi",
                "ifname",
                "wlan0",
                "con-name",
                _,
                "ssid",
                "Office-5G",
                "wifi-sec.key-mgmt",
                "wpa-psk",
                "wifi-sec.psk",
                "secret123",
            ] => ok("Connection added."),
            ["--wait", "20", "con", "up", "id", _, "ifname", "wlan0"] => {
                connected_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                ok("Device 'wlan0' successfully activated.")
            }
            ["con", "delete", "id", "Office-5G"] => ok(""),
            ["con", "modify", "id", _, "connection.id", "Office-5G"] => ok(""),
            ["-g", "IP4.ADDRESS", "dev", "show", "wlan0"] => ok("192.168.66.13/24\n"),
            [
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY",
                "dev",
                "wifi",
                "list",
                "--rescan",
                "no",
                "ifname",
                "wlan0",
            ] => ok("*:Office-5G:82:WPA2\n"),
            _ => ok(""),
        });

        let st0 = get_wifi_status(&nmcli);
        assert_eq!(st0.mode, "dual");
        assert_eq!(st0.hotspot_interface.as_deref(), Some("wlan1"));
        assert_eq!(st0.hotspot_ssid.as_deref(), Some("DOSO-THUNDER03"));
        assert_eq!(st0.client_interface.as_deref(), Some("wlan0"));
        assert!(!st0.connected);

        // Scan deduplicates Office-5G (keeping 82% / 5G), filters out self hotspot DOSO-THUNDER03, unescapes colon.
        let scan = scan_wifi_networks(&nmcli);
        assert_eq!(scan.networks.len(), 2);
        assert_eq!(scan.networks[0].ssid, "Office-5G");
        assert_eq!(scan.networks[0].signal_percent, 82);
        assert_eq!(scan.networks[0].band.as_deref(), Some("5G"));
        assert_eq!(scan.networks[1].ssid, "Guest:Cafe");
        assert!(!scan.networks[1].secured);

        // Refuses connecting to self hotspot or forgetting hotspot!
        assert_eq!(
            connect_wifi(
                &nmcli,
                &WifiConnectRequest {
                    ssid: "DOSO-THUNDER03".into(),
                    password: None
                }
            )
            .unwrap_err()
            .0,
            "cannot_connect_self_hotspot"
        );
        assert_eq!(
            forget_wifi(
                &nmcli,
                &WifiForgetRequest {
                    ssid: "DOSO-THUNDER03".into()
                }
            )
            .unwrap_err()
            .0,
            "cannot_forget_hotspot"
        );

        // Connect external Wi-Fi strictly on wlan0 without touching wlan1 hotspot!
        let res = connect_wifi(
            &nmcli,
            &WifiConnectRequest {
                ssid: "Office-5G".into(),
                password: Some("secret123".into()),
            },
        )
        .unwrap();
        assert!(res.ok);
        assert!(!res.rolled_back_to_hotspot);
        assert!(res.status.connected);
        assert_eq!(res.status.ssid.as_deref(), Some("Office-5G"));
        assert_eq!(res.status.ip_address.as_deref(), Some("192.168.66.13"));
        assert_eq!(res.status.hotspot_interface.as_deref(), Some("wlan1"));

        let calls = nmcli.recorded();
        assert!(
            calls.iter().all(|c| !c.iter().any(|a| a == "wlan1")),
            "hotspot interface wlan1 must never be mutated during STA provisioning"
        );
    }

    #[test]
    fn single_nic_connect_failure_automatically_rolls_back_to_hotspot() {
        let nmcli = FakeNmcli::new(|args| match args {
            ["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"] => {
                ok("wlan0:wifi:connected:dog-hotspot\n")
            }
            ["-t", "-f", "NAME,TYPE,DEVICE", "con", "show"] => {
                ok("dog-hotspot:802-11-wireless:wlan0\n")
            }
            [
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "dog-hotspot",
            ] => ok("DOSO-001\nap\nshared\n192.168.50.1/24\n"),
            [
                "con",
                "add",
                "type",
                "wifi",
                "ifname",
                "wlan0",
                "con-name",
                _,
                "ssid",
                "BadWifi",
                "802-11-wireless.hidden",
                "yes",
                "wifi-sec.key-mgmt",
                "wpa-psk",
                "wifi-sec.psk",
                "wrongpw",
            ] => ok("Connection added."),
            ["--wait", "20", "con", "up", "id", _, "ifname", "wlan0"] => Ok(CmdOutput {
                success: false,
                stdout: String::new(),
                stderr:
                    "Error: Connection activation failed: Secrets were required, but not provided."
                        .into(),
            }),
            ["con", "delete", "id", _] => ok(""),
            ["con", "up", "id", "dog-hotspot"] => ok("Connection successfully activated."),
            _ => ok(""),
        });

        let res = connect_wifi(
            &nmcli,
            &WifiConnectRequest {
                ssid: "BadWifi".into(),
                password: Some("wrongpw".into()),
            },
        )
        .unwrap();
        assert!(!res.ok);
        assert_eq!(res.error_code.as_deref(), Some("auth_failed"));
        assert!(res.rolled_back_to_hotspot);
        let calls = nmcli.recorded();
        assert!(
            calls
                .iter()
                .any(|c| c == &["con", "up", "id", "dog-hotspot"])
        );
        assert!(
            calls.iter().any(|c| c.len() >= 4
                && c[0] == "con"
                && c[1] == "delete"
                && c[3].starts_with("doso-sta-try-")),
            "failed staged profile must be cleaned up"
        );
    }

    #[test]
    fn wrong_password_preserves_existing_saved_wifi_profile() {
        let nmcli = FakeNmcli::new(|args| match args {
            ["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"] => {
                ok("wlan0:wifi:connected:Office-5G\nwlan1:wifi:connected:dog-hotspot\n")
            }
            ["-t", "-f", "NAME,TYPE,DEVICE", "con", "show"] => {
                ok("dog-hotspot:802-11-wireless:wlan1\nOffice-5G:802-11-wireless:wlan0\n")
            }
            [
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "dog-hotspot",
            ] => ok("DOSO-03\nap\nshared\n192.168.50.1/24\n"),
            [
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "Office-5G",
            ] => ok("Office-5G\ninfrastructure\nauto\n\n"),
            ["--wait", "20", "con", "up", "id", _, "ifname", "wlan0"] => Ok(CmdOutput {
                success: false,
                stdout: String::new(),
                stderr: "Error: Secrets were required, but not provided.".into(),
            }),
            _ => ok(""),
        });

        let res = connect_wifi(
            &nmcli,
            &WifiConnectRequest {
                ssid: "Office-5G".into(),
                password: Some("badpass123".into()),
            },
        )
        .unwrap();
        assert!(!res.ok);
        assert_eq!(res.error_code.as_deref(), Some("auth_failed"));
        let calls = nmcli.recorded();
        assert!(
            calls
                .iter()
                .all(|c| c != &["con", "delete", "id", "Office-5G"]),
            "existing working Office-5G profile must NOT be deleted when new password fails"
        );
    }

    #[test]
    fn hidden_ssid_falls_back_to_staged_profile_on_not_found() {
        let nmcli = FakeNmcli::new(|args| match args {
            ["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"] => {
                ok("wlan0:wifi:disconnected:--\nwlan1:wifi:connected:dog-hotspot\n")
            }
            ["-t", "-f", "NAME,TYPE,DEVICE", "con", "show"] => {
                ok("dog-hotspot:802-11-wireless:wlan1\n")
            }
            [
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "dog-hotspot",
            ] => ok("DOSO-03\nap\nshared\n192.168.50.1/24\n"),
            [
                "--wait",
                "20",
                "dev",
                "wifi",
                "connect",
                "HiddenLab",
                "password",
                "labpass88",
                "ifname",
                "wlan0",
            ] => Ok(CmdOutput {
                success: false,
                stdout: String::new(),
                stderr: "Error: No network with SSID 'HiddenLab' found.".into(),
            }),
            ["--wait", "20", "con", "up", "id", _, "ifname", "wlan0"] => {
                ok("Device 'wlan0' successfully activated.")
            }
            _ => ok(""),
        });

        let res = connect_wifi(
            &nmcli,
            &WifiConnectRequest {
                ssid: "HiddenLab".into(),
                password: Some("labpass88".into()),
            },
        )
        .unwrap();
        assert!(res.ok);
        let calls = nmcli.recorded();
        assert!(
            calls
                .iter()
                .any(|c| c.contains(&"802-11-wireless.hidden".to_string()))
        );
    }
}
