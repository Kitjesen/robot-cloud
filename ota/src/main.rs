use anyhow::{Context, Result};
use doso_ota::{
    BoardProfile, CloudPollConfig, DEFAULT_KEEP_HISTORY, DEFAULT_MIN_VBUS_V, DEFAULT_OTA_UNIT,
    HttpSafetyPreCheck, ServerOptions, SystemHealthCheck, Updater, UpdaterConfig,
    serve_with_options,
};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};

fn env_path_opt(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn env_str_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn default_staging_dir() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        PathBuf::from("/ota")
            .is_dir()
            .then(|| PathBuf::from("/ota/staging"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let command = std::env::args().nth(1).unwrap_or_else(|| "inspect".into());
    if matches!(command.as_str(), "--version" | "-V" | "version") {
        println!("doso-ota {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if matches!(command.as_str(), "--help" | "-h" | "help") {
        println!("usage: doso-ota <inspect | job | serve | version>");
        return Ok(());
    }
    let root = env_path_opt("DOSO_OTA_ROOT").unwrap_or_else(|| "/var/lib/doso-ota".into());
    let staging_dir = env_path_opt("DOSO_OTA_STAGING_DIR").or_else(default_staging_dir);
    let releases_dir = env_path_opt("DOSO_OTA_RELEASES_DIR");
    let current_link = env_path_opt("DOSO_OTA_CURRENT_LINK");
    let last_good_link = env_path_opt("DOSO_OTA_LAST_GOOD_LINK");
    let components_root = env_path_opt("DOSO_OTA_COMPONENTS_ROOT");
    let keep_history = std::env::var("DOSO_OTA_KEEP_HISTORY")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_KEEP_HISTORY);
    let require_can_read_only = matches!(
        std::env::var("DOSO_OTA_REQUIRE_CAN_READ_ONLY")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "TRUE" | "yes")
    );
    let min_vbus_v = std::env::var("DOSO_OTA_MIN_VBUS_V")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .unwrap_or(DEFAULT_MIN_VBUS_V);
    let ota_unit = env_str_opt("DOSO_OTA_UNIT").unwrap_or_else(|| DEFAULT_OTA_UNIT.into());

    let env_hw_rev = env_str_opt("DOSO_HARDWARE_REVISION");
    let board_profile = BoardProfile::load_from_env(env_hw_rev.as_deref().unwrap_or(""))?;
    let hardware_revision = env_hw_rev.unwrap_or_else(|| board_profile.hardware_revision.clone());

    let config = UpdaterConfig {
        root,
        device_id: std::env::var("DOSO_DEVICE_ID").context("DOSO_DEVICE_ID")?,
        model: std::env::var("DOSO_MODEL").context("DOSO_MODEL")?,
        hardware_revision,
        bootloader_version: std::env::var("DOSO_BOOTLOADER_VERSION")
            .context("DOSO_BOOTLOADER_VERSION")?,
        brainstem_version: std::env::var("DOSO_BRAINSTEM_VERSION")
            .context("DOSO_BRAINSTEM_VERSION")?,
        current_version: std::env::var("DOSO_BRAINSTEM_RELEASE")
            .context("DOSO_BRAINSTEM_RELEASE")?,
        battery_percent: std::env::var("DOSO_BATTERY_PERCENT")
            .unwrap_or_else(|_| "100".into())
            .parse()?,
        online: env_bool("DOSO_DEVICE_ONLINE")?,
        task_running: env_bool("DOSO_TASK_RUNNING")?,
        boot_id_path: env_path_opt("DOSO_OTA_BOOT_ID")
            .unwrap_or_else(|| "/run/doso/brainstem.boot_id".into()),
        verify_key_path: std::env::var_os("DOSO_OTA_VERIFY_KEY")
            .map(PathBuf::from)
            .context("DOSO_OTA_VERIFY_KEY")?,
        brainstem_unit: std::env::var("DOSO_BRAINSTEM_UNIT")
            .unwrap_or_else(|_| "doso-brainstem.service".into()),
        staging_dir,
        releases_dir,
        current_link,
        last_good_link,
        components_root,
        keep_history,
        require_can_read_only,
        min_vbus_v,
        ota_unit,
        policy_admin_url: env_str_opt("DOSO_POLICY_ADMIN_URL"),
        policy_admin_token: env_str_opt("DOSO_POLICY_ADMIN_TOKEN"),
        allow_insecure_http_loopback: std::env::var("DOSO_OTA_ALLOW_HTTP").as_deref() == Ok("1"),
    };
    let mut updater = Updater::new(config)?.with_board_profile(board_profile);
    if let Ok(safety) = HttpSafetyPreCheck::from_env() {
        updater = updater.with_safety_check(Arc::new(safety));
    }
    match command.as_str() {
        "inspect" => println!(
            "{}",
            serde_json::to_string_pretty(&updater.inspect_output())?
        ),
        "job" => println!("{}", serde_json::to_string_pretty(&updater.job()?)?),
        "serve" => {
            let bind = std::env::var("DOSO_OTA_BIND")
                .unwrap_or_else(|_| "127.0.0.1:13147".into())
                .parse::<SocketAddr>()?;
            let token = env_str_opt("DOSO_OTA_TOKEN");
            let lan_signed_only = matches!(
                std::env::var("DOSO_OTA_LAN_SIGNED_ONLY")
                    .ok()
                    .as_deref()
                    .map(str::trim),
                Some("1" | "true" | "TRUE" | "yes")
            );
            let health = SystemHealthCheck::from_env().ok();
            if let Some(ref h) = health {
                updater = updater.with_health_check(Arc::new(h.clone()));
            }
            let cloud = CloudPollConfig::from_env();
            let wifi_fix = doso_ota::remediate_self_hotspot_loop(&doso_ota::SystemNmcliRunner);
            if !wifi_fix.disabled_autoconnect_profiles.is_empty()
                || wifi_fix.disconnected_self_loop_iface.is_some()
            {
                eprintln!(
                    "ota_wifi_self_loop_remediated: disabled_autoconnect={:?} disconnected_iface={:?}",
                    wifi_fix.disabled_autoconnect_profiles, wifi_fix.disconnected_self_loop_iface
                );
            }
            serve_with_options(
                updater,
                bind,
                token,
                health,
                cloud,
                ServerOptions {
                    lan_signed_only,
                    ..ServerOptions::default()
                },
            )
            .await?;
        }
        _ => anyhow::bail!("commands: inspect | job | serve"),
    }
    Ok(())
}

fn env_bool(name: &str) -> Result<bool> {
    match std::env::var(name)?.as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => anyhow::bail!("{name} must be true or false"),
    }
}
