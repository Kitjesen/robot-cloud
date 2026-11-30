use serde::Serialize;
use serde_json::Value;
use std::{
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

const DEFAULT_BRAINSTEM_HEALTH_URL: &str = "http://127.0.0.1:5054/health";
const DEFAULT_VOICE_API_HEALTH_URL: &str = "http://127.0.0.1:8770/api/health";
const DEFAULT_VOICE_AUDIO_HEALTH_URL: &str = "http://127.0.0.1:8780/health";
const DEFAULT_GO2RTC_STREAMS_URL: &str = "http://127.0.0.1:1984/api/streams";
const DEFAULT_LINGTU_HEALTH_URL: &str = "http://127.0.0.1:5050/api/v1/health";
const DEFAULT_LINGTU_CAMERA_URL: &str = "http://127.0.0.1:5050/api/v1/camera/status";
const PROBE_TIMEOUT: Duration = Duration::from_millis(650);
const CACHE_TTL: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone)]
pub struct HardwareProbeConfig {
    pub brainstem_health_url: String,
    pub voice_api_health_url: String,
    pub voice_audio_health_url: String,
    pub go2rtc_streams_url: String,
    pub lingtu_health_url: String,
    pub lingtu_camera_url: String,
    pub probe_sysfs: bool,
}

impl Default for HardwareProbeConfig {
    fn default() -> Self {
        Self {
            brainstem_health_url: std::env::var("DOSO_OTA_BRAINSTEM_HEALTH_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_BRAINSTEM_HEALTH_URL.to_owned()),
            voice_api_health_url: std::env::var("DOSO_HW_VOICE_API_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_VOICE_API_HEALTH_URL.to_owned()),
            voice_audio_health_url: std::env::var("DOSO_HW_VOICE_AUDIO_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_VOICE_AUDIO_HEALTH_URL.to_owned()),
            go2rtc_streams_url: std::env::var("DOSO_HW_GO2RTC_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_GO2RTC_STREAMS_URL.to_owned()),
            lingtu_health_url: std::env::var("DOSO_HW_LINGTU_HEALTH_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_LINGTU_HEALTH_URL.to_owned()),
            lingtu_camera_url: std::env::var("DOSO_HW_LINGTU_CAMERA_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_LINGTU_CAMERA_URL.to_owned()),
            probe_sysfs: cfg!(target_os = "linux"),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MotorsHardwareStatus {
    pub reachable: bool,
    pub brainstem_ready: bool,
    pub online_count: u8,
    pub total_count: u8,
    pub can_up_count: u8,
    pub can_total_count: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firmware_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub motor_output_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cms_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vbus_min_v: Option<f32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImuHardwareStatus {
    pub online: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hz: Option<f32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceHardwareStatus {
    pub service_online: bool,
    pub audio_runtime_online: bool,
    pub board_connected: bool,
    pub mic_streaming: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CameraHardwareStatus {
    pub front_online: bool,
    pub rear_online: bool,
    pub streaming: bool,
    pub stream_count: u8,
    pub usb_device_present: bool,
    pub depth_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth_fps: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_fps: Option<f32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LidarHardwareStatus {
    pub service_online: bool,
    pub online: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hz: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub odom_hz: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracking_status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HardwareStatusReport {
    pub observed_at_ms: i64,
    pub motors: MotorsHardwareStatus,
    pub imu: ImuHardwareStatus,
    pub voice: VoiceHardwareStatus,
    pub camera: CameraHardwareStatus,
    pub lidar: LidarHardwareStatus,
}

pub struct HardwareStatusCache {
    config: HardwareProbeConfig,
    client: reqwest::Client,
    cached: Mutex<Option<(Instant, HardwareStatusReport)>>,
}

impl HardwareStatusCache {
    pub fn new(config: HardwareProbeConfig) -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(PROBE_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            client,
            cached: Mutex::new(None),
        }
    }

    pub async fn get_or_refresh(&self) -> HardwareStatusReport {
        {
            let guard = self.cached.lock().await;
            if let Some((at, ref report)) = *guard
                && at.elapsed() < CACHE_TTL
            {
                return report.clone();
            }
        }
        let fresh = probe_hardware(&self.client, &self.config).await;
        let mut guard = self.cached.lock().await;
        *guard = Some((Instant::now(), fresh.clone()));
        fresh
    }
}

async fn fetch_json(client: &reqwest::Client, url: &str) -> Option<Value> {
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

fn count_up_can_interfaces_in(net_root: &Path) -> u8 {
    let mut up = 0u8;
    for idx in 0..4 {
        let dir = net_root.join(format!("can{idx}"));
        if !dir.exists() {
            continue;
        }
        let oper = std::fs::read_to_string(dir.join("operstate"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if oper == "up" {
            up += 1;
            continue;
        }
        // SocketCAN interfaces frequently report operstate="unknown" even when IFF_UP (0x1) is set.
        if let Ok(flags_raw) = std::fs::read_to_string(dir.join("flags")) {
            let cleaned = flags_raw.trim().trim_start_matches("0x");
            if u32::from_str_radix(cleaned, 16).is_ok_and(|f| (f & 1) != 0) {
                up += 1;
            }
        }
    }
    up
}

fn detect_usb_camera_present_in(usb_root: &Path, dev_root: &Path) -> bool {
    // Detect Orbbec (2bc5) or Intel RealSense (8086) USB depth cameras even when V4L2 nodes are unbound.
    if let Ok(entries) = std::fs::read_dir(usb_root) {
        for entry in entries.flatten() {
            let vid = std::fs::read_to_string(entry.path().join("idVendor"))
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if vid == "2bc5" || vid == "8086" {
                return true;
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(dev_root) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("video"))
            {
                return true;
            }
        }
    }
    false
}

fn stream_entry_active(entry: &Value) -> (bool, bool) {
    let producers = entry
        .get("producers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if producers.is_empty() {
        return (false, false);
    }
    let receiving = producers.iter().any(|p| {
        let bytes = p.get("bytes_recv").and_then(Value::as_u64).unwrap_or(0);
        let recv_packets = p
            .get("receivers")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|r| r.get("packets").and_then(Value::as_u64).unwrap_or(0) > 0)
            });
        bytes > 0 || recv_packets
    });
    (true, receiving)
}

fn summarize_camera(
    go2rtc: Option<&Value>,
    lingtu_cam: Option<&Value>,
    usb_device_present: bool,
) -> CameraHardwareStatus {
    let mut front_configured = false;
    let mut front_streaming = false;
    let mut rear_configured = false;
    let mut rear_streaming = false;

    if let Some(map) = go2rtc.and_then(Value::as_object) {
        for (name, val) in map {
            let lower = name.to_ascii_lowercase();
            let (configured, receiving) = stream_entry_active(val);
            if lower == "rear" || lower == "cam_rear" || lower.contains("rear") {
                rear_configured |= configured;
                rear_streaming |= receiving;
            } else {
                front_configured |= configured;
                front_streaming |= receiving;
            }
        }
    }

    let color_fps = lingtu_cam
        .and_then(|v| v.get("color"))
        .and_then(|c| c.get("fps"))
        .and_then(Value::as_f64)
        .map(|f| f as f32)
        .filter(|f| *f > 0.0);
    let depth_fps = lingtu_cam
        .and_then(|v| v.get("depth"))
        .and_then(|d| d.get("fps"))
        .and_then(Value::as_f64)
        .map(|f| f as f32)
        .filter(|f| *f > 0.0);
    let lingtu_available = lingtu_cam
        .and_then(|v| v.get("available"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let front_online = front_streaming
        || (front_configured && usb_device_present)
        || color_fps.is_some()
        || lingtu_available;
    let rear_online = rear_streaming || (rear_configured && usb_device_present);
    let streaming = front_streaming || rear_streaming || color_fps.is_some();
    let stream_count = u8::from(front_online) + u8::from(rear_online);
    let depth_status = if depth_fps.is_some() {
        "active".to_owned()
    } else if front_online || usb_device_present {
        "standby".to_owned()
    } else {
        "offline".to_owned()
    };

    CameraHardwareStatus {
        front_online,
        rear_online,
        streaming,
        stream_count,
        usb_device_present,
        depth_status,
        depth_fps,
        color_fps,
    }
}

pub async fn probe_hardware(
    client: &reqwest::Client,
    cfg: &HardwareProbeConfig,
) -> HardwareStatusReport {
    let (bs_json, voice_api_json, voice_audio_json, go2rtc_json, lingtu_json, lingtu_cam_json) = tokio::join!(
        fetch_json(client, &cfg.brainstem_health_url),
        fetch_json(client, &cfg.voice_api_health_url),
        fetch_json(client, &cfg.voice_audio_health_url),
        fetch_json(client, &cfg.go2rtc_streams_url),
        fetch_json(client, &cfg.lingtu_health_url),
        fetch_json(client, &cfg.lingtu_camera_url),
    );

    let (can_up_count, usb_camera_present) = if cfg.probe_sysfs {
        tokio::task::spawn_blocking(|| {
            (
                count_up_can_interfaces_in(Path::new("/sys/class/net")),
                detect_usb_camera_present_in(Path::new("/sys/bus/usb/devices"), Path::new("/dev")),
            )
        })
        .await
        .unwrap_or((0, false))
    } else {
        (0, false)
    };

    let motors = match bs_json.as_ref() {
        Some(v) => {
            let mask = v
                .get("online_mask")
                .and_then(Value::as_u64)
                .map(|m| (m & 0xFFFF) as u16);
            let online_count = mask.map(|m| m.count_ones() as u8).unwrap_or(0);
            let firmware_version = v
                .get("version")
                .and_then(Value::as_str)
                .map(|s| s.trim().trim_start_matches(['v', 'V']).to_owned())
                .filter(|s| !s.is_empty());
            MotorsHardwareStatus {
                reachable: true,
                brainstem_ready: v
                    .get("brainstem_ready")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                online_count,
                total_count: 16,
                can_up_count: if cfg.probe_sysfs {
                    can_up_count
                } else if online_count == 16 {
                    4
                } else {
                    0
                },
                can_total_count: 4,
                firmware_version,
                motor_output_enabled: v.get("motor_output_enabled").and_then(Value::as_bool),
                cms_state: v
                    .get("cms_state")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
                vbus_min_v: v
                    .get("vbus_min_v")
                    .and_then(Value::as_f64)
                    .map(|f| f as f32),
            }
        }
        None => MotorsHardwareStatus {
            reachable: false,
            brainstem_ready: false,
            online_count: 0,
            total_count: 16,
            can_up_count,
            can_total_count: 4,
            firmware_version: None,
            motor_output_enabled: None,
            cms_state: None,
            vbus_min_v: None,
        },
    };

    let slam_obj = lingtu_json
        .as_ref()
        .and_then(|v| v.get("sensors"))
        .and_then(|s| s.get("slam"));

    let imu_hz = slam_obj
        .and_then(|s| s.get("imu_input_hz"))
        .and_then(Value::as_f64)
        .map(|f| f as f32)
        .filter(|f| *f > 0.0);
    let imu_fresh = bs_json
        .as_ref()
        .and_then(|v| v.get("imu_fresh"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let imu = ImuHardwareStatus {
        online: imu_fresh || imu_hz.is_some_and(|hz| hz >= 10.0),
        hz: imu_hz,
    };

    let service_online = voice_api_json
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let audio_runtime_online = voice_audio_json
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let board_connected = voice_audio_json.as_ref().is_some_and(|v| {
        let usb_ok = v
            .get("usb_connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let bridge_ok = v
            .get("usb_bridge_alive")
            .and_then(Value::as_bool)
            .unwrap_or(usb_ok);
        let devices = v.get("devices").and_then(Value::as_u64).unwrap_or(0);
        (usb_ok && bridge_ok) || devices > 0
    });
    let mic_streaming = voice_audio_json
        .as_ref()
        .and_then(|v| v.get("streaming_mic"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let volume = voice_api_json
        .as_ref()
        .and_then(|v| v.get("volume"))
        .or_else(|| voice_audio_json.as_ref().and_then(|v| v.get("volume")))
        .and_then(Value::as_u64)
        .map(|v| v.min(100) as u8);
    let live_state = voice_api_json
        .as_ref()
        .and_then(|v| v.get("live_state"))
        .or_else(|| voice_audio_json.as_ref().and_then(|v| v.get("live_state")))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let voice_version = voice_api_json
        .as_ref()
        .and_then(|v| v.get("version"))
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_start_matches(['v', 'V']).to_owned())
        .filter(|s| !s.is_empty());
    let role_name = voice_api_json
        .as_ref()
        .and_then(|v| v.get("role_name"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let voice = VoiceHardwareStatus {
        service_online,
        audio_runtime_online,
        board_connected,
        mic_streaming,
        volume,
        live_state,
        version: voice_version,
        role_name,
    };

    let camera = summarize_camera(
        go2rtc_json.as_ref(),
        lingtu_cam_json.as_ref(),
        usb_camera_present,
    );

    let lidar_hz = slam_obj
        .and_then(|s| s.get("lidar_input_hz"))
        .and_then(Value::as_f64)
        .map(|f| f as f32)
        .filter(|f| *f > 0.0);
    let odom_hz = slam_obj
        .and_then(|s| s.get("odom_hz"))
        .and_then(Value::as_f64)
        .map(|f| f as f32)
        .filter(|f| *f > 0.0);
    let tracking_status = slam_obj
        .and_then(|s| s.get("status"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let lidar = LidarHardwareStatus {
        service_online: lingtu_json.is_some(),
        online: lidar_hz.is_some_and(|hz| hz >= 0.5),
        hz: lidar_hz,
        odom_hz,
        tracking_status,
    };

    let observed_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    HardwareStatusReport {
        observed_at_ms,
        motors,
        imu,
        voice,
        camera,
        lidar,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::get};
    use serde_json::json;
    use tokio::net::TcpListener;

    #[test]
    fn summarize_camera_detects_go2rtc_stream_even_when_lingtu_camera_not_loaded() {
        let go2rtc = json!({
            "cam": {
                "producers": [
                    {
                        "bytes_recv": 2048000,
                        "receivers": [{ "packets": 4200 }]
                    }
                ]
            }
        });
        let lingtu_not_loaded = json!({
            "available": false,
            "status": "not_loaded",
            "color": { "fps": 0.0 },
            "depth": { "fps": 0.0 }
        });
        let cam = summarize_camera(Some(&go2rtc), Some(&lingtu_not_loaded), true);
        assert!(cam.front_online);
        assert!(cam.streaming);
        assert!(!cam.rear_online);
        assert_eq!(cam.stream_count, 1);
        assert_eq!(cam.depth_status, "standby");

        // Offline when no stream, no go2rtc, and no USB camera.
        let off = summarize_camera(None, Some(&lingtu_not_loaded), false);
        assert!(!off.front_online);
        assert!(!off.streaming);
        assert_eq!(off.stream_count, 0);
        assert_eq!(off.depth_status, "offline");
    }

    #[tokio::test]
    async fn probe_hardware_aggregates_all_subsystems_concurrently() {
        let app = Router::new()
            .route(
                "/bs/health",
                get(|| async {
                    Json(json!({
                        "ok": true,
                        "version": "v0.0.7",
                        "brainstem_ready": true,
                        "online_mask": 65535,
                        "imu_fresh": true,
                        "motor_output_enabled": false,
                        "cms_state": "grounded",
                        "vbus_min_v": 56.4
                    }))
                }),
            )
            .route(
                "/voice/api",
                get(|| async {
                    Json(json!({
                        "ok": true,
                        "version": "0.1.2",
                        "voice_online": true,
                        "volume": 90,
                        "live_state": "idle",
                        "role_name": "默认伙伴"
                    }))
                }),
            )
            .route(
                "/voice/audio",
                get(|| async {
                    Json(json!({
                        "ok": true,
                        "devices": 1,
                        "usb_connected": true,
                        "usb_bridge_alive": true,
                        "streaming_mic": true,
                        "volume": 90
                    }))
                }),
            )
            .route(
                "/go2rtc/streams",
                get(|| async {
                    Json(json!({
                        "cam": { "producers": [{ "bytes_recv": 99999 }] },
                        "rear": { "producers": [{ "bytes_recv": 55555 }] }
                    }))
                }),
            )
            .route(
                "/lingtu/health",
                get(|| async {
                    Json(json!({
                        "status": "ok",
                        "sensors": {
                            "slam": {
                                "status": "tracking",
                                "lidar_input_hz": 10.0,
                                "imu_input_hz": 198.2,
                                "odom_hz": 9.5
                            }
                        }
                    }))
                }),
            )
            .route(
                "/lingtu/cam",
                get(|| async {
                    Json(json!({
                        "available": true,
                        "color": { "fps": 30.0 },
                        "depth": { "fps": 15.0 }
                    }))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cache = HardwareStatusCache::new(HardwareProbeConfig {
            brainstem_health_url: format!("http://{addr}/bs/health"),
            voice_api_health_url: format!("http://{addr}/voice/api"),
            voice_audio_health_url: format!("http://{addr}/voice/audio"),
            go2rtc_streams_url: format!("http://{addr}/go2rtc/streams"),
            lingtu_health_url: format!("http://{addr}/lingtu/health"),
            lingtu_camera_url: format!("http://{addr}/lingtu/cam"),
            probe_sysfs: false,
        });
        let rep = cache.get_or_refresh().await;
        assert!(rep.motors.reachable);
        assert_eq!(rep.motors.online_count, 16);
        assert_eq!(rep.motors.firmware_version.as_deref(), Some("0.0.7"));
        assert!(rep.imu.online);
        assert!(rep.imu.hz.unwrap() > 190.0);
        assert!(rep.voice.service_online);
        assert!(rep.voice.board_connected);
        assert!(rep.voice.mic_streaming);
        assert_eq!(rep.voice.version.as_deref(), Some("0.1.2"));
        assert!(rep.camera.front_online);
        assert!(rep.camera.rear_online);
        assert_eq!(rep.camera.stream_count, 2);
        assert_eq!(rep.camera.depth_status, "active");
        assert!(rep.lidar.online);
        assert_eq!(rep.lidar.tracking_status.as_deref(), Some("tracking"));

        srv.abort();
    }
}
