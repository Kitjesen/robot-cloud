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
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0usize;
    let mut copy_from = 0usize;
    let mut no_email_until = 0usize;

    while i < n {
        let b = bytes[i];

        // Fast-skip UTF-8 multibyte chars (e.g. CJK): none can begin an ASCII PII/secret token.
        if b >= 0x80 {
            let ch_len = utf8_char_len(b);
            i = (i + ch_len).min(n);
            continue;
        }

        // 1. Redact `Bearer <token>` or URL-encoded `Bearer%20<token>`
        if (b == b'B' || b == b'b') && n - i >= 7 {
            let prefix_len = if bytes[i..i + 7].eq_ignore_ascii_case(b"bearer ") {
                Some(7)
            } else if n - i >= 9 && bytes[i..i + 9].eq_ignore_ascii_case(b"bearer%20") {
                Some(9)
            } else {
                None
            };
            if let Some(plen) = prefix_len {
                let tok_start = i + plen;
                let mut j = tok_start;
                while j < n && !is_token_stop(input, bytes, j) {
                    j += if bytes[j] < 0x80 {
                        1
                    } else {
                        utf8_char_len(bytes[j])
                    };
                }
                if j > tok_start {
                    out.push_str(&input[copy_from..i]);
                    out.push_str("Bearer [REDACTED]");
                    i = j;
                    copy_from = j;
                    continue;
                }
            }
        }

        // 2. Redact `doso1.<...>` or `sk-<...>` secret tokens
        if (b == b'd' && bytes[i..].starts_with(b"doso1."))
            || (b == b's' && bytes[i..].starts_with(b"sk-"))
        {
            let mut j = i;
            while j < n
                && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'.' | b'_' | b'-'))
            {
                j += 1;
            }
            if j - i >= 10 {
                out.push_str(&input[copy_from..i]);
                out.push_str("[REDACTED]");
                i = j;
                copy_from = j;
                continue;
            }
        }

        // 3. Redact PRC 18-digit ID numbers and 11-digit Chinese mobile numbers
        //    (both contiguous and space/hyphen grouped: `138-1234-5678`, `310101 19900101 123X`).
        if b.is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_digit()) {
            let mut j = i;
            while j < n && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let digit_len = j - i;

            // Contiguous 18-digit PRC ID (17 digits + X/x or 18 digits)
            if digit_len == 17
                && j < n
                && matches!(bytes[j], b'x' | b'X')
                && (j + 1 == n || !bytes[j + 1].is_ascii_alphanumeric())
            {
                out.push_str(&input[copy_from..i]);
                out.push_str("[ID_REDACTED]");
                i = j + 1;
                copy_from = i;
                continue;
            }
            if digit_len == 18 {
                out.push_str(&input[copy_from..i]);
                out.push_str("[ID_REDACTED]");
                i = j;
                copy_from = i;
                continue;
            }
            // Contiguous 11-digit PRC mobile (1[3-9]xxxxxxxxx)
            if digit_len == 11 && b == b'1' && (b'3'..=b'9').contains(&bytes[i + 1]) {
                out.push_str(&input[copy_from..i]);
                out.push_str("[PHONE_REDACTED]");
                i = j;
                copy_from = i;
                continue;
            }
            // Grouped PRC ID: 6 digits + [ -] + 8 digits + [ -] + 3 digits + [0-9xX]
            if digit_len == 6
                && let Some(end) = match_grouped_prc_id(bytes, i)
            {
                out.push_str(&input[copy_from..i]);
                out.push_str("[ID_REDACTED]");
                i = end;
                copy_from = i;
                continue;
            }
            // Grouped PRC mobile: 1[3-9]d + [ -] + 4 digits + [ -] + 4 digits
            if digit_len == 3
                && b == b'1'
                && (b'3'..=b'9').contains(&bytes[i + 1])
                && let Some(end) = match_grouped_prc_mobile(bytes, i)
            {
                out.push_str(&input[copy_from..i]);
                out.push_str("[PHONE_REDACTED]");
                i = end;
                copy_from = i;
                continue;
            }
        }

        // 4. Redact email addresses (`local@domain.tld`) in guaranteed O(N) total time
        if i >= no_email_until && is_email_byte(b) {
            let mut j = i;
            let mut at_pos = None;
            let mut dot_after_at = false;
            let mut hit_second_at = false;
            while j < n && (is_email_byte(bytes[j]) || bytes[j] == b'@') {
                if bytes[j] == b'@' {
                    if at_pos.is_some() {
                        hit_second_at = true;
                        break;
                    }
                    at_pos = Some(j);
                } else if let Some(at) = at_pos
                    && bytes[j] == b'.'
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
                out.push_str(&input[copy_from..i]);
                out.push_str("[EMAIL_REDACTED]");
                i = j;
                copy_from = i;
                no_email_until = j;
                continue;
            }
            no_email_until = if hit_second_at {
                at_pos.map_or(j, |at| at + 1)
            } else {
                j
            };
        }

        i += 1;
    }

    if copy_from == 0 {
        return input.to_string();
    }
    out.push_str(&input[copy_from..]);
    out
}

#[inline]
fn utf8_char_len(first_byte: u8) -> usize {
    if first_byte < 0x80 {
        1
    } else if first_byte < 0xE0 {
        2
    } else if first_byte < 0xF0 {
        3
    } else {
        4
    }
}

#[inline]
fn is_token_stop(input: &str, bytes: &[u8], pos: usize) -> bool {
    let b = bytes[pos];
    if b < 0x80 {
        b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b',' | b';' | b'&' | b'#')
    } else {
        input[pos..].chars().next().is_some_and(char::is_whitespace)
    }
}

#[inline]
fn is_sep(b: u8) -> bool {
    b == b'-' || b == b' '
}

#[inline]
fn all_digits(bytes: &[u8], start: usize, len: usize) -> bool {
    start + len <= bytes.len() && bytes[start..start + len].iter().all(u8::is_ascii_digit)
}

#[inline]
fn match_grouped_prc_mobile(bytes: &[u8], i: usize) -> Option<usize> {
    // 3 digits already verified at i..i+3; expect [ -] + 4 digits + [ -] + 4 digits (total 13 bytes)
    let end = i + 13;
    if end > bytes.len() {
        return None;
    }
    if !is_sep(bytes[i + 3]) || !is_sep(bytes[i + 8]) {
        return None;
    }
    if !all_digits(bytes, i + 4, 4) || !all_digits(bytes, i + 9, 4) {
        return None;
    }
    if end < bytes.len() && bytes[end].is_ascii_digit() {
        return None;
    }
    Some(end)
}

#[inline]
fn match_grouped_prc_id(bytes: &[u8], i: usize) -> Option<usize> {
    // 6 digits already verified at i..i+6; expect [ -] + 8 digits + [ -] + 3 digits + [0-9xX] (total 20 bytes)
    let end = i + 20;
    if end > bytes.len() {
        return None;
    }
    if !is_sep(bytes[i + 6]) || !is_sep(bytes[i + 15]) {
        return None;
    }
    if !all_digits(bytes, i + 7, 8) || !all_digits(bytes, i + 16, 3) {
        return None;
    }
    let last = bytes[i + 19];
    if !(last.is_ascii_digit() || matches!(last, b'x' | b'X')) {
        return None;
    }
    if end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
        return None;
    }
    Some(end)
}

#[inline]
fn is_email_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

#[cfg(test)]
mod tests {
    use super::scrub_text_pii;

    #[test]
    fn redacts_grouped_phones_ids_and_url_encoded_bearer() {
        let raw = "phone1=138-1234-5678 phone2=138 1234 5678 id=310101 19900101 123X \
                   id2=310101-19900101-1234 auth=Bearer%20secret1234567890&x=1 \
                   date=2026-12-05 ip=192.168.1.100";
        let scrubbed = scrub_text_pii(raw);
        assert!(!scrubbed.contains("138-1234-5678"));
        assert!(!scrubbed.contains("138 1234 5678"));
        assert!(!scrubbed.contains("310101 19900101 123X"));
        assert!(!scrubbed.contains("310101-19900101-1234"));
        assert!(!scrubbed.contains("secret1234567890"));
        assert!(scrubbed.contains("date=2026-12-05"));
        assert!(scrubbed.contains("ip=192.168.1.100"));
        assert!(scrubbed.contains("&x=1"));
    }

    #[test]
    fn handles_double_at_email_and_linear_time_on_16k() {
        assert_eq!(scrub_text_pii("a@b@c.com"), "a@[EMAIL_REDACTED]");
        let adversarial = "a".repeat(16 * 1024);
        assert_eq!(scrub_text_pii(&adversarial), adversarial);
    }
}
