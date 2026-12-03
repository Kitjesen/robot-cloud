use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::{AuthError, AuthenticatedDevice, Channel};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceDailyUsage {
    pub chat_requests: u64,
    pub prompt_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub asr_sessions: u64,
    pub tts_sessions: u64,
    pub realtime_sessions: u64,
    pub audio_seconds: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DailyLedgerFile {
    day: String,
    devices: HashMap<String, DeviceDailyUsage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageAuditRecord<'a> {
    pub ts: String,
    pub device_id: &'a str,
    pub turn_id: &'a str,
    pub channel: &'a str,
    pub purpose: &'a str,
    pub upstream: &'a str,
    pub model: &'a str,
    pub status: u16,
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub failover_used: bool,
}

struct MeteringInner {
    day: String,
    devices: HashMap<String, DeviceDailyUsage>,
    ttft_samples_ms: Vec<u64>,
    last_flush: Instant,
    dirty: bool,
}

pub struct MeteringStore {
    state_dir: Option<PathBuf>,
    default_daily_tokens: u64,
    default_daily_audio_sec: u64,
    inner: Mutex<MeteringInner>,
}

impl MeteringStore {
    pub fn new(
        state_dir: Option<PathBuf>,
        default_daily_tokens: u64,
        default_daily_audio_sec: u64,
    ) -> Self {
        let today = current_day_key();
        let mut devices = HashMap::new();
        if let Some(dir) = &state_dir {
            let _ = std::fs::create_dir_all(dir);
            let snapshot_path = dir.join("daily-usage.json");
            if let Ok(raw) = std::fs::read_to_string(&snapshot_path)
                && let Ok(file) = serde_json::from_str::<DailyLedgerFile>(&raw)
                && file.day == today
            {
                devices = file.devices;
            }
        }
        Self {
            state_dir,
            default_daily_tokens,
            default_daily_audio_sec,
            inner: Mutex::new(MeteringInner {
                day: today,
                devices,
                ttft_samples_ms: Vec::with_capacity(256),
                last_flush: Instant::now(),
                dirty: false,
            }),
        }
    }

    pub fn check_budget(
        &self,
        device: &AuthenticatedDevice,
        channel: Channel,
    ) -> Result<(), AuthError> {
        let mut guard = self.inner.lock().expect("metering mutex poisoned");
        Self::roll_day_locked(&mut guard);
        let entry = guard.devices.get(&device.device_id);
        match channel {
            Channel::Chat => {
                let limit = device
                    .daily_token_limit
                    .unwrap_or(self.default_daily_tokens);
                if limit > 0
                    && let Some(u) = entry
                    && u.total_tokens >= limit
                {
                    return Err(AuthError {
                        status: StatusCode::TOO_MANY_REQUESTS,
                        code: "daily_token_budget_exceeded",
                        message: format!("daily token budget exceeded ({limit} tokens/day)"),
                    });
                }
            }
            Channel::Asr | Channel::Tts | Channel::Realtime => {
                let limit = device
                    .daily_audio_sec_limit
                    .unwrap_or(self.default_daily_audio_sec);
                if limit > 0
                    && let Some(u) = entry
                    && u.audio_seconds >= limit
                {
                    return Err(AuthError {
                        status: StatusCode::TOO_MANY_REQUESTS,
                        code: "daily_audio_budget_exceeded",
                        message: format!("daily audio budget exceeded ({limit} sec/day)"),
                    });
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_chat(
        &self,
        device_id: &str,
        turn_id: &str,
        purpose: &str,
        upstream: &str,
        model: &str,
        status: u16,
        ttft_ms: Option<u64>,
        duration_ms: u64,
        prompt_tokens: u64,
        cached_tokens: u64,
        completion_tokens: u64,
        total_tokens: u64,
        bytes_in: u64,
        bytes_out: u64,
        failover_used: bool,
    ) {
        let effective_total = if total_tokens > 0 {
            total_tokens
        } else {
            prompt_tokens.saturating_add(completion_tokens)
        };
        let snapshot_to_write = {
            let mut guard = self.inner.lock().expect("metering mutex poisoned");
            Self::roll_day_locked(&mut guard);
            let entry = guard.devices.entry(device_id.to_string()).or_default();
            entry.chat_requests += 1;
            entry.prompt_tokens += prompt_tokens;
            entry.cached_tokens += cached_tokens;
            entry.completion_tokens += completion_tokens;
            entry.total_tokens += effective_total;
            entry.bytes_in += bytes_in;
            entry.bytes_out += bytes_out;
            if let Some(ms) = ttft_ms {
                if guard.ttft_samples_ms.len() >= 512 {
                    guard.ttft_samples_ms.remove(0);
                }
                guard.ttft_samples_ms.push(ms);
            }
            guard.dirty = true;
            self.maybe_snapshot_locked(&mut guard)
        };

        if let Some((dir, ledger)) = snapshot_to_write {
            write_daily_snapshot(&dir, &ledger);
        }
        self.append_audit(&UsageAuditRecord {
            ts: Utc::now().to_rfc3339(),
            device_id,
            turn_id,
            channel: "chat",
            purpose,
            upstream,
            model,
            status,
            ttft_ms,
            duration_ms,
            prompt_tokens,
            cached_tokens,
            completion_tokens,
            total_tokens: effective_total,
            bytes_in,
            bytes_out,
            failover_used,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_audio_session(
        &self,
        device_id: &str,
        turn_id: &str,
        channel: Channel,
        upstream: &str,
        model: &str,
        duration_ms: u64,
        bytes_in: u64,
        bytes_out: u64,
        status: u16,
    ) {
        let secs = duration_ms.div_ceil(1000).max(1);
        let snapshot_to_write = {
            let mut guard = self.inner.lock().expect("metering mutex poisoned");
            Self::roll_day_locked(&mut guard);
            let entry = guard.devices.entry(device_id.to_string()).or_default();
            match channel {
                Channel::Asr => entry.asr_sessions += 1,
                Channel::Tts => entry.tts_sessions += 1,
                Channel::Realtime => entry.realtime_sessions += 1,
                Channel::Chat => {}
            }
            entry.audio_seconds += secs;
            entry.bytes_in += bytes_in;
            entry.bytes_out += bytes_out;
            guard.dirty = true;
            self.maybe_snapshot_locked(&mut guard)
        };

        if let Some((dir, ledger)) = snapshot_to_write {
            write_daily_snapshot(&dir, &ledger);
        }
        self.append_audit(&UsageAuditRecord {
            ts: Utc::now().to_rfc3339(),
            device_id,
            turn_id,
            channel: channel.as_str(),
            purpose: channel.as_str(),
            upstream,
            model,
            status,
            ttft_ms: None,
            duration_ms,
            prompt_tokens: 0,
            cached_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            bytes_in,
            bytes_out,
            failover_used: false,
        });
    }

    pub fn flush_now(&self) {
        let snapshot = {
            let mut guard = self.inner.lock().expect("metering mutex poisoned");
            let Some(dir) = self.state_dir.clone() else {
                return;
            };
            guard.dirty = false;
            guard.last_flush = Instant::now();
            Some((
                dir,
                DailyLedgerFile {
                    day: guard.day.clone(),
                    devices: guard.devices.clone(),
                },
            ))
        };
        if let Some((dir, ledger)) = snapshot {
            write_daily_snapshot(&dir, &ledger);
        }
    }

    pub fn summary_json(&self) -> serde_json::Value {
        let mut guard = self.inner.lock().expect("metering mutex poisoned");
        Self::roll_day_locked(&mut guard);
        let mut total_tokens = 0u64;
        let mut total_cached_tokens = 0u64;
        let mut total_audio_sec = 0u64;
        let mut total_bytes_in = 0u64;
        let mut total_bytes_out = 0u64;
        for u in guard.devices.values() {
            total_tokens += u.total_tokens;
            total_cached_tokens += u.cached_tokens;
            total_audio_sec += u.audio_seconds;
            total_bytes_in += u.bytes_in;
            total_bytes_out += u.bytes_out;
        }
        let (ttft_avg, ttft_p95) = compute_ttft_stats(&guard.ttft_samples_ms);
        json!({
            "day": guard.day,
            "active_devices_today": guard.devices.len(),
            "total_tokens_today": total_tokens,
            "total_cached_tokens_today": total_cached_tokens,
            "total_audio_seconds_today": total_audio_sec,
            "total_bytes_in_today": total_bytes_in,
            "total_bytes_out_today": total_bytes_out,
            "chat_ttft_avg_ms": ttft_avg,
            "chat_ttft_p95_ms": ttft_p95,
            "devices": guard.devices,
        })
    }

    pub fn totals_for_prom(&self) -> (u64, u64, u64, u64, u64, u64, u64) {
        let mut guard = self.inner.lock().expect("metering mutex poisoned");
        Self::roll_day_locked(&mut guard);
        let mut total_tokens = 0u64;
        let mut total_cached_tokens = 0u64;
        let mut total_audio_sec = 0u64;
        let mut total_bytes_in = 0u64;
        let mut total_bytes_out = 0u64;
        for u in guard.devices.values() {
            total_tokens += u.total_tokens;
            total_cached_tokens += u.cached_tokens;
            total_audio_sec += u.audio_seconds;
            total_bytes_in += u.bytes_in;
            total_bytes_out += u.bytes_out;
        }
        let (ttft_avg, ttft_p95) = compute_ttft_stats(&guard.ttft_samples_ms);
        (
            total_tokens,
            total_cached_tokens,
            total_audio_sec,
            total_bytes_in,
            total_bytes_out,
            ttft_avg,
            ttft_p95,
        )
    }

    fn roll_day_locked(inner: &mut MeteringInner) {
        let today = current_day_key();
        if inner.day != today {
            inner.day = today;
            inner.devices.clear();
            inner.dirty = true;
        }
    }

    fn maybe_snapshot_locked(
        &self,
        inner: &mut MeteringInner,
    ) -> Option<(PathBuf, DailyLedgerFile)> {
        let dir = self.state_dir.as_ref()?;
        if !inner.dirty || inner.last_flush.elapsed() < Duration::from_secs(5) {
            return None;
        }
        inner.dirty = false;
        inner.last_flush = Instant::now();
        Some((
            dir.clone(),
            DailyLedgerFile {
                day: inner.day.clone(),
                devices: inner.devices.clone(),
            },
        ))
    }

    fn append_audit(&self, record: &UsageAuditRecord<'_>) {
        let Some(dir) = &self.state_dir else {
            return;
        };
        let path = dir.join("usage-audit.jsonl");
        if let Ok(line) = serde_json::to_string(record)
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn current_day_key() -> String {
    Utc::now().format("%Y-%m-%d").to_string()
}

fn write_daily_snapshot(dir: &Path, ledger: &DailyLedgerFile) {
    let target = dir.join("daily-usage.json");
    let tmp = dir.join("daily-usage.json.tmp");
    if let Ok(raw) = serde_json::to_vec_pretty(ledger)
        && std::fs::write(&tmp, raw).is_ok()
    {
        let _ = std::fs::rename(&tmp, &target);
    }
}

fn compute_ttft_stats(samples: &[u64]) -> (u64, u64) {
    if samples.is_empty() {
        return (0, 0);
    }
    let sum: u64 = samples.iter().copied().sum();
    let avg = sum / samples.len() as u64;
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() * 95).div_ceil(100)).saturating_sub(1);
    (avg, sorted[idx.min(sorted.len() - 1)])
}
