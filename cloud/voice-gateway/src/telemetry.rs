use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Channel;
use crate::chat::{auth_error_response, json_error};

const MAX_TELEMETRY_BYTES: usize = 16 * 1024;

pub async fn handle_telemetry_event(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let device = match state.auth.authenticate(&headers, Channel::Chat) {
        Ok(d) => d,
        Err(err) => {
            state.metrics.auth_rejected.fetch_add(1, Ordering::Relaxed);
            return auth_error_response(err);
        }
    };

    if body.len() > MAX_TELEMETRY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "telemetry_too_large",
            "blackbox event payload exceeds 16 KiB limit",
        );
    }

    let payload: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(v) if v.is_object() => v,
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "telemetry payload must be a JSON object",
            );
        }
    };

    let trigger = payload
        .get("trigger")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unspecified")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(48)
        .collect::<String>();

    let turn_id = headers
        .get("x-turn-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default();

    state
        .metrics
        .blackbox_events
        .fetch_add(1, Ordering::Relaxed);

    if let Some(dir) = &state.config.state_dir {
        let _ = std::fs::create_dir_all(dir);
        let path = dir.join("blackbox-events.jsonl");
        let sanitized = scrub_json_pii(&payload);
        let record = json!({
            "ts": Utc::now().to_rfc3339(),
            "device_id": device.device_id,
            "turn_id": turn_id,
            "trigger": trigger,
            "event": sanitized,
        });
        if let Ok(line) = serde_json::to_string(&record)
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    }

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "device_id": device.device_id,
            "turn_id": turn_id,
            "trigger": trigger,
        })),
    )
        .into_response()
}

pub fn scrub_json_pii(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(scrub_text_pii(s)),
        Value::Array(arr) => Value::Array(arr.iter().map(scrub_json_pii).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), scrub_json_pii(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub fn scrub_text_pii(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let n = chars.len();
    let mut i = 0;

    while i < n {
        // Redact `doso1.<...>`, `sk-<...>`, or `Bearer <...>` secret tokens
        let rest = &input[char_byte_offset(input, i)..];
        if rest.len() >= 7
            && rest
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
        {
            let mut j = i + 7;
            while j < n && !chars[j].is_whitespace() && !matches!(chars[j], '"' | '\'' | ',' | ';')
            {
                j += 1;
            }
            if j > i + 7 {
                out.push_str("Bearer [REDACTED]");
                i = j;
                continue;
            }
        }
        if rest.starts_with("doso1.") || rest.starts_with("sk-") {
            let mut j = i;
            while j < n && (chars[j].is_ascii_alphanumeric() || matches!(chars[j], '.' | '_' | '-'))
            {
                j += 1;
            }
            if j - i >= 10 {
                out.push_str("[REDACTED]");
                i = j;
                continue;
            }
        }

        // Redact 18-digit PRC ID numbers or 11-digit Chinese mobile numbers (1[3-9]xxxxxxxxx)
        if chars[i].is_ascii_digit() && (i == 0 || !chars[i - 1].is_ascii_digit()) {
            let mut j = i;
            while j < n && chars[j].is_ascii_digit() {
                j += 1;
            }
            let digit_len = j - i;
            if digit_len == 17 && j < n && matches!(chars[j], 'x' | 'X') {
                out.push_str("[ID_REDACTED]");
                i = j + 1;
                continue;
            }
            if digit_len == 18 {
                out.push_str("[ID_REDACTED]");
                i = j;
                continue;
            }
            if digit_len == 11 && chars[i] == '1' && ('3'..='9').contains(&chars[i + 1]) {
                out.push_str("[PHONE_REDACTED]");
                i = j;
                continue;
            }
        }

        // Redact email addresses (`local@domain.tld`)
        if is_email_char(chars[i]) {
            let mut j = i;
            let mut at_pos = None;
            let mut dot_after_at = false;
            while j < n && (is_email_char(chars[j]) || chars[j] == '@') {
                if chars[j] == '@' {
                    if at_pos.is_some() {
                        break;
                    }
                    at_pos = Some(j);
                } else if let Some(at) = at_pos
                    && chars[j] == '.'
                    && j > at + 1
                {
                    dot_after_at = true;
                }
                j += 1;
            }
            if let Some(at) = at_pos
                && at > i
                && dot_after_at
                && j > at + 3
            {
                out.push_str("[EMAIL_REDACTED]");
                i = j;
                continue;
            }
        }

        out.push(chars[i]);
        i += 1;
    }
    out
}

fn char_byte_offset(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

fn is_email_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}
