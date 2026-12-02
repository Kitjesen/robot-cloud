use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[derive(Debug, Clone, Default)]
struct UpstreamCircuit {
    consecutive_failures: u32,
    open_until: Option<Instant>,
    total_trips: u64,
}

pub struct CircuitBreakerRegistry {
    failure_threshold: u32,
    cooldown: Duration,
    circuits: Mutex<HashMap<String, UpstreamCircuit>>,
}

impl CircuitBreakerRegistry {
    pub fn new(failure_threshold: u32, cooldown: Duration) -> Self {
        Self {
            failure_threshold: failure_threshold.max(1),
            cooldown,
            circuits: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_open(&self, upstream: &str) -> bool {
        let mut guard = self.circuits.lock().expect("circuit mutex poisoned");
        let Some(entry) = guard.get_mut(upstream) else {
            return false;
        };
        if let Some(until) = entry.open_until {
            if Instant::now() < until {
                return true;
            }
            // Cooldown elapsed -> allow half-open probe
            entry.open_until = None;
        }
        false
    }

    pub fn record_success(&self, upstream: &str) {
        let mut guard = self.circuits.lock().expect("circuit mutex poisoned");
        let entry = guard.entry(upstream.to_string()).or_default();
        entry.consecutive_failures = 0;
        entry.open_until = None;
    }

    pub fn record_failure(&self, upstream: &str) -> bool {
        let mut guard = self.circuits.lock().expect("circuit mutex poisoned");
        let entry = guard.entry(upstream.to_string()).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= self.failure_threshold {
            entry.open_until = Some(Instant::now() + self.cooldown);
            entry.total_trips = entry.total_trips.saturating_add(1);
            return true;
        }
        false
    }

    pub fn snapshot_json(&self) -> Value {
        let guard = self.circuits.lock().expect("circuit mutex poisoned");
        let now = Instant::now();
        let mut map = serde_json::Map::new();
        for (name, entry) in guard.iter() {
            let open_remaining_sec = entry
                .open_until
                .and_then(|u| u.checked_duration_since(now))
                .map(|d| d.as_secs())
                .unwrap_or(0);
            map.insert(
                name.clone(),
                json!({
                    "state": if open_remaining_sec > 0 { "open" } else { "closed" },
                    "consecutive_failures": entry.consecutive_failures,
                    "open_remaining_sec": open_remaining_sec,
                    "total_trips": entry.total_trips,
                }),
            );
        }
        Value::Object(map)
    }
}
