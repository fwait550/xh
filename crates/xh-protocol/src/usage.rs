//! Remote provider quota & usage report wire types shared by daemon, TUI, CLI, and Web.
use serde::{Deserialize, Serialize};

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct UsageWindow {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub limit_reached: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct UsageBreakdown {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct ProviderUsage {
    pub provider: String,
    pub provider_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// `"ok"` | `"error"` | `"unsupported"` | `"not_signed_in"`
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<UsageWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub breakdown: Vec<UsageBreakdown>,
    pub fetched_at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct UsageReport {
    pub providers: Vec<ProviderUsage>,
    pub fetched_at_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_report_round_trips_json() {
        let report = UsageReport {
            providers: vec![ProviderUsage {
                provider: "google".into(),
                provider_name: "Google (AI Plan & Gemini)".into(),
                account: Some("dev@example.com".into()),
                plan: Some("AI Ultra".into()),
                status: "ok".into(),
                error: None,
                credits: None,
                windows: vec![UsageWindow {
                    label: "Monthly allowance".into(),
                    used_percent: Some(12.5),
                    remaining_percent: Some(87.5),
                    detail: None,
                    resets_at_ms: Some(1_800_000_000_000),
                    limit_reached: false,
                }],
                breakdown: vec![UsageBreakdown {
                    label: "gemini-4-neon".into(),
                    value: "12.5%".into(),
                }],
                fetched_at_ms: 1_798_000_000_000,
            }],
            fetched_at_ms: 1_798_000_000_000,
        };
        let json = serde_json::to_string(&report).unwrap();
        let decoded: UsageReport = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, report);
    }
}
