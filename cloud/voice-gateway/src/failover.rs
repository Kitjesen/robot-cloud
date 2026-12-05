use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[derive(Default)]
struct UpstreamCircuit {
    consecutive_failures: u32,
    open_until: Option<Instant>,
    total_trips: u64,
}

impl UpstreamCircuit {
    fn snapshot(&self, now: Instant) -> Value {
        let remaining = self
            .open_until
            .map(|until| until.saturating_duration_since(now))
            .unwrap_or_default();
        json!({
            "state": if remaining.is_zero() { "closed" } else { "open" },
            "consecutive_failures": self.consecutive_failures,
            "open_remaining_sec": remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0),
            "total_trips": self.total_trips,
        })
    }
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

    pub fn is_open(&self, deployment: &str) -> bool {
        let guard = self.circuits.lock().expect("circuit mutex poisoned");
        guard
            .get(deployment)
            .and_then(|entry| entry.open_until)
            .is_some_and(|until| Instant::now() < until)
    }

    pub fn record_success(&self, deployment: &str) {
        let mut guard = self.circuits.lock().expect("circuit mutex poisoned");
        if let Some(entry) = guard.get_mut(deployment) {
            if entry.total_trips == 0 {
                guard.remove(deployment);
            } else {
                entry.consecutive_failures = 0;
                entry.open_until = None;
            }
        }
    }

    pub fn record_failure(&self, deployment: &str) -> bool {
        let mut guard = self.circuits.lock().expect("circuit mutex poisoned");
        let entry = guard.entry(deployment.to_owned()).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        let now = Instant::now();
        if entry.consecutive_failures >= self.failure_threshold
            && entry.open_until.is_none_or(|until| until <= now)
        {
            entry.open_until = Some(now + self.cooldown);
            entry.total_trips = entry.total_trips.saturating_add(1);
            return true;
        }
        false
    }

    pub fn snapshot_json(&self) -> Value {
        let guard = self.circuits.lock().expect("circuit mutex poisoned");
        let now = Instant::now();
        Value::Object(
            guard
                .iter()
                .map(|(key, state)| (key.clone(), state.snapshot(now)))
                .collect(),
        )
    }

    pub fn snapshot_for(&self, deployments: impl Iterator<Item = String>) -> Value {
        let guard = self.circuits.lock().expect("circuit mutex poisoned");
        let now = Instant::now();
        let closed = UpstreamCircuit::default();
        Value::Object(
            deployments
                .map(|key| {
                    let value = guard.get(&key).unwrap_or(&closed).snapshot(now);
                    (key, value)
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_failures_and_recovery_are_isolated() {
        let circuits = CircuitBreakerRegistry::new(2, Duration::from_secs(60));
        let heavy = "dashscope:qwen4-max";
        let fast = "dashscope:qwen3.8-flash";
        assert!(!circuits.record_failure(heavy));
        circuits.record_success(fast);
        assert!(circuits.record_failure(heavy));
        assert!(circuits.is_open(heavy));
        assert!(!circuits.is_open(fast));
        assert!(!circuits.record_failure(heavy)); // another in-flight failure during cooldown
        let states = circuits.snapshot_for([heavy.to_owned(), fast.to_owned()].into_iter());
        assert_eq!(states[heavy]["total_trips"], 1);
        assert_eq!(states[fast]["state"], "closed");
        assert!(circuits.snapshot_json().get(fast).is_none());

        circuits.record_success(heavy);
        assert!(!circuits.is_open(heavy));
        assert!(!circuits.record_failure(heavy));
        assert_eq!(circuits.snapshot_json()[heavy]["consecutive_failures"], 1);
    }

    #[test]
    fn snapshot_reports_open_until_cooldown_expires() {
        let until = Instant::now() + Duration::from_secs(10);
        let circuit = UpstreamCircuit {
            open_until: Some(until),
            ..Default::default()
        };
        let almost = circuit.snapshot(until - Duration::from_nanos(1));
        assert_eq!(almost["state"], "open");
        assert_eq!(almost["open_remaining_sec"], 1);
        let expired = circuit.snapshot(until);
        assert_eq!(expired["state"], "closed");
        assert_eq!(expired["open_remaining_sec"], 0);
    }
}
