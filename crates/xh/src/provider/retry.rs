use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};

/// Automatic retry policy for transient network, HTTP, and pre-output stream errors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RetryPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2_000,
            max_delay_ms: 60_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryDecision {
    Retry { server_delay: Option<Duration> },
    NoRetry,
}

/// Patterns that indicate permanent account/quota/context/auth errors where
/// retrying after a few seconds will not help (referencing pi and fx).
const NON_RETRYABLE_PATTERNS: &[&str] = &[
    "insufficient_quota",
    "quota_exceeded",
    "usage_limit_exceeded",
    "subscription_sharing_usage_limit_exceeded",
    "billing_hard_limit",
    "credit balance is too low",
    "reached your monthly",
    "usage limit for this billing period",
    "high-usage tier",
    "context_length_exceeded",
    "maximum context length",
    "prompt is too long",
    "input is too long",
    "invalid_api_key",
    "invalid_grant",
    "authentication_error",
];

/// In-band SSE/stream error patterns that are transient when no visible output
/// has been emitted yet.
const RETRYABLE_STREAM_PATTERNS: &[&str] = &[
    "overloaded",
    "rate_limit",
    "rate limit",
    "too many requests",
    "temporarily unavailable",
    "service unavailable",
    "server_error",
    "internal server error",
    "bad gateway",
    "gateway timeout",
    "connection reset",
    "unexpected eof",
    "incomplete response",
    "try again",
];

pub(crate) fn is_non_retryable_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    NON_RETRYABLE_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

pub(crate) fn classify_network_error(err: &reqwest::Error) -> bool {
    if err.is_builder() || err.is_redirect() {
        return false;
    }
    err.is_connect() || err.is_timeout() || err.is_body() || err.is_request()
}

pub(crate) fn classify_http_status(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
) -> RetryDecision {
    if is_non_retryable_body(body) {
        return RetryDecision::NoRetry;
    }
    if let Some(flag) = headers
        .get("x-should-retry")
        .and_then(|value| value.to_str().ok())
    {
        if flag.eq_ignore_ascii_case("false") {
            return RetryDecision::NoRetry;
        }
        if flag.eq_ignore_ascii_case("true") {
            return RetryDecision::Retry {
                server_delay: parse_retry_after(headers),
            };
        }
    }
    let code = status.as_u16();
    let retryable = matches!(code, 408 | 409 | 429 | 500..=599);
    if retryable {
        RetryDecision::Retry {
            server_delay: parse_retry_after(headers),
        }
    } else {
        RetryDecision::NoRetry
    }
}

pub(crate) fn classify_stream_error(message: &str) -> bool {
    if is_non_retryable_body(message) {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    RETRYABLE_STREAM_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(raw) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        && let Ok(ms) = raw.parse::<f64>()
        && ms.is_finite()
        && ms >= 0.0
    {
        return Some(Duration::from_millis(ms.round() as u64));
    }

    let raw = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)?;
    if let Ok(seconds) = raw.parse::<f64>()
        && seconds.is_finite()
        && seconds >= 0.0
    {
        return Some(Duration::from_millis((seconds * 1_000.0).round() as u64));
    }
    parse_http_date_delay(raw, SystemTime::now())
}

/// Compute the wait duration for 1-based retry `attempt` (`1..=policy.max_retries`).
/// Returns `None` when retries are disabled, exhausted, or server `Retry-After`
/// exceeds `policy.max_delay_ms`.
pub(crate) fn compute_delay(
    policy: &RetryPolicy,
    attempt: u32,
    server_delay: Option<Duration>,
) -> Option<Duration> {
    if !policy.enabled || attempt == 0 || attempt > policy.max_retries {
        return None;
    }
    if let Some(delay) = server_delay {
        if delay.as_millis() > u128::from(policy.max_delay_ms) {
            return None;
        }
        return Some(delay);
    }
    if policy.base_delay_ms == 0 {
        return Some(Duration::ZERO);
    }
    let shift = attempt.saturating_sub(1).min(16);
    let raw = policy
        .base_delay_ms
        .saturating_mul(1u64 << shift)
        .min(policy.max_delay_ms);
    let jittered = apply_jitter(raw, jitter_fraction());
    Some(Duration::from_millis(
        jittered.clamp(100, policy.max_delay_ms.max(100)),
    ))
}

fn jitter_fraction() -> f64 {
    // Uniform value in [-0.2, +0.2] using v4 UUID entropy (no extra deps).
    let bits = (uuid::Uuid::new_v4().as_u128() & 0xffff) as f64 / 65535.0;
    (bits * 0.4) - 0.2
}

fn apply_jitter(base_ms: u64, fraction: f64) -> u64 {
    let scaled = (base_ms as f64) * (1.0 + fraction);
    if !scaled.is_finite() || scaled <= 0.0 {
        0
    } else {
        scaled.round() as u64
    }
}

pub(crate) fn concise_http_reason(status: StatusCode) -> String {
    match status.as_u16() {
        408 => "HTTP 408 request timeout".to_owned(),
        409 => "HTTP 409 conflict".to_owned(),
        429 => "HTTP 429 rate limited".to_owned(),
        500 => "HTTP 500 server error".to_owned(),
        502 => "HTTP 502 bad gateway".to_owned(),
        503 => "HTTP 503 service unavailable".to_owned(),
        504 => "HTTP 504 gateway timeout".to_owned(),
        529 => "HTTP 529 overloaded".to_owned(),
        code => format!("HTTP {code}"),
    }
}

pub(crate) fn format_delay(delay_ms: u64) -> String {
    if delay_ms < 1_000 {
        format!("{delay_ms}ms")
    } else if delay_ms.is_multiple_of(1_000) {
        format!("{}s", delay_ms / 1_000)
    } else {
        format!("{:.1}s", delay_ms as f64 / 1_000.0)
    }
}

/// Parses RFC 7231 IMF-fixdate (e.g. `Wed, 21 Oct 2015 07:28:00 GMT`) into a
/// remaining delay relative to `now`.
fn parse_http_date_delay(raw: &str, now: SystemTime) -> Option<Duration> {
    let ts = parse_imf_fixdate(raw)?;
    let now_secs = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(ts.saturating_sub(now_secs)))
}

fn parse_imf_fixdate(raw: &str) -> Option<u64> {
    let rest = raw.split_once(',')?.1.trim();
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month: u32 = match parts[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let time_parts: Vec<&str> = parts[3].split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hour: u64 = time_parts[0].parse().ok()?;
    let minute: u64 = time_parts[1].parse().ok()?;
    let second: u64 = time_parts[2].parse().ok()?;
    if !(1..=31).contains(&day) || hour >= 24 || minute >= 60 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3_600 + minute * 60 + second.min(59))
}

/// Howard Hinnant's civil-from-epoch day count (1970-01-01 == 0).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn classifies_retryable_and_non_retryable_http_statuses() {
        let headers = HeaderMap::new();
        for code in [408, 409, 429, 500, 502, 503, 504, 529] {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(
                classify_http_status(status, &headers, "temporary failure"),
                RetryDecision::Retry { server_delay: None },
                "expected HTTP {code} to be retryable"
            );
        }
        for code in [400, 401, 402, 403, 404, 413, 422] {
            let status = StatusCode::from_u16(code).unwrap();
            assert_eq!(
                classify_http_status(status, &headers, "client error"),
                RetryDecision::NoRetry,
                "expected HTTP {code} not to be retryable"
            );
        }
    }

    #[test]
    fn respects_x_should_retry_header() {
        let mut deny = HeaderMap::new();
        deny.insert("x-should-retry", HeaderValue::from_static("false"));
        assert_eq!(
            classify_http_status(StatusCode::TOO_MANY_REQUESTS, &deny, "slow down"),
            RetryDecision::NoRetry
        );

        let mut allow = HeaderMap::new();
        allow.insert("x-should-retry", HeaderValue::from_static("true"));
        assert_eq!(
            classify_http_status(StatusCode::BAD_REQUEST, &allow, "transient"),
            RetryDecision::Retry { server_delay: None }
        );
    }

    #[test]
    fn does_not_retry_quota_or_context_overflow_429() {
        let headers = HeaderMap::new();
        for body in [
            r#"{"error":{"type":"insufficient_quota","message":"You exceeded your current quota"}}"#,
            r#"{"error":{"code":"usage_limit_exceeded"}}"#,
            "Your credit balance is too low to access the Anthropic API",
            r#"{"error":{"code":"context_length_exceeded"}}"#,
        ] {
            assert_eq!(
                classify_http_status(StatusCode::TOO_MANY_REQUESTS, &headers, body),
                RetryDecision::NoRetry,
                "expected body not to be retried: {body}"
            );
        }
    }

    #[test]
    fn parses_retry_after_headers_and_caps_server_delay() {
        let mut ms_headers = HeaderMap::new();
        ms_headers.insert("retry-after-ms", HeaderValue::from_static("1500"));
        assert_eq!(
            parse_retry_after(&ms_headers),
            Some(Duration::from_millis(1500))
        );

        let mut sec_headers = HeaderMap::new();
        sec_headers.insert("retry-after", HeaderValue::from_static("3"));
        assert_eq!(
            parse_retry_after(&sec_headers),
            Some(Duration::from_secs(3))
        );

        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // 1_700_000_000 == Tue, 14 Nov 2023 22:13:20 GMT
        assert_eq!(
            parse_http_date_delay("Tue, 14 Nov 2023 22:13:35 GMT", now),
            Some(Duration::from_secs(15))
        );

        let policy = RetryPolicy::default();
        assert_eq!(
            compute_delay(&policy, 1, Some(Duration::from_secs(120))),
            None
        );
        assert_eq!(
            compute_delay(&policy, 1, Some(Duration::from_secs(5))),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn computes_exponential_backoff_and_respects_limits() {
        let policy = RetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2_000,
            max_delay_ms: 5_000,
        };
        let d1 = compute_delay(&policy, 1, None).unwrap().as_millis();
        assert!((1_600..=2_400).contains(&d1), "d1={d1}");
        let d2 = compute_delay(&policy, 2, None).unwrap().as_millis();
        assert!((3_200..=4_800).contains(&d2), "d2={d2}");
        let d3 = compute_delay(&policy, 3, None).unwrap().as_millis();
        assert!((4_000..=5_000).contains(&d3), "d3={d3}");
        assert_eq!(compute_delay(&policy, 4, None), None);

        let disabled = RetryPolicy {
            enabled: false,
            ..policy
        };
        assert_eq!(compute_delay(&disabled, 1, None), None);
    }

    #[test]
    fn classifies_pre_output_stream_errors() {
        assert!(classify_stream_error("overloaded_error: Overloaded"));
        assert!(classify_stream_error("unexpected EOF while reading stream"));
        assert!(!classify_stream_error("invalid_api_key"));
        assert!(!classify_stream_error("insufficient_quota"));
    }
}
