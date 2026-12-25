//! Remote account quota & usage inspector for signed-in providers (`auth.json`).
//!
//! Queries only signed-in accounts that expose a remote quota/usage endpoint
//! (ignoring custom `models.json` gateways such as aggregators and API-key-only
//! providers without a remote quota API).
use super::{
    catalog::{ProviderSpec, resolve_provider},
    flow::AuthManager,
    store::{AuthStore, StoredCredential},
};
use anyhow::{Context, Result, bail};
use reqwest::{
    Client,
    header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT},
};
use serde_json::Value;
use std::{
    env,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use xh_protocol::usage::{ProviderUsage, UsageBreakdown, UsageReport, UsageWindow};

const FETCH_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_BODY_BYTES: usize = 256 * 1024;

/// Whether a saved `auth.json` credential kind for `provider_id` supports remote
/// quota reporting.
pub(crate) fn supports_remote_usage_kind(provider_id: &str, credential_kind: Option<&str>) -> bool {
    matches!(
        (provider_id, credential_kind),
        (
            "anthropic" | "github-copilot" | "google" | "openai-codex" | "vercel-gateway" | "xai",
            Some("oauth"),
        ) | ("openrouter", Some("oauth" | "api_key"))
    )
}

pub(crate) fn supports_remote_usage(provider_id: &str, cred: &StoredCredential) -> bool {
    supports_remote_usage_kind(provider_id, Some(cred.credential_kind()))
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn usage_test_base() -> Option<String> {
    env::var("XH_TEST_USAGE_BASE_URL")
        .ok()
        .or_else(|| env::var("XH_TEST_OAUTH_BASE_URL").ok())
        .map(|v| v.trim().trim_end_matches('/').to_owned())
        .filter(|v| !v.is_empty())
}

/// Fetch remote quota/usage for all signed-in quota-capable accounts (when
/// `provider_filter` is `None`) or for a single requested provider.
pub(crate) async fn fetch_usage(
    profile_dir: &Path,
    client: &Client,
    provider_filter: Option<&str>,
) -> Result<UsageReport> {
    fetch_usage_with_base(profile_dir, client, provider_filter, usage_test_base()).await
}

async fn fetch_usage_with_base(
    profile_dir: &Path,
    client: &Client,
    provider_filter: Option<&str>,
    test_base: Option<String>,
) -> Result<UsageReport> {
    let fetched_at = now_ms();
    let creds = AuthStore::read(profile_dir)?;

    if let Some(raw_filter) = provider_filter.map(str::trim).filter(|s| !s.is_empty()) {
        let Some(spec) = resolve_provider(raw_filter) else {
            return Ok(UsageReport {
                providers: vec![ProviderUsage {
                    provider: raw_filter.to_owned(),
                    provider_name: raw_filter.to_owned(),
                    account: None,
                    plan: None,
                    status: "unsupported".into(),
                    error: Some(format!(
                        "Unknown provider '{raw_filter}'. Remote usage is only available for signed-in accounts."
                    )),
                    credits: None,
                    windows: vec![],
                    breakdown: vec![],
                    fetched_at_ms: fetched_at,
                }],
                fetched_at_ms: fetched_at,
            });
        };
        let usage = match creds.get(spec.id) {
            None => ProviderUsage {
                provider: spec.id.to_owned(),
                provider_name: spec.name.to_owned(),
                account: None,
                plan: None,
                status: "not_signed_in".into(),
                error: Some(format!(
                    "Not signed in to {}. Use /login {} to connect an account.",
                    spec.name, spec.id
                )),
                credits: None,
                windows: vec![],
                breakdown: vec![],
                fetched_at_ms: fetched_at,
            },
            Some(cred) if !supports_remote_usage(spec.id, cred) => ProviderUsage {
                provider: spec.id.to_owned(),
                provider_name: spec.name.to_owned(),
                account: cred.account_hint(),
                plan: None,
                status: "unsupported".into(),
                error: Some(
                    "Remote quota reporting is not available for this sign-in method (account OAuth sign-in required)."
                        .into(),
                ),
                credits: None,
                windows: vec![],
                breakdown: vec![],
                fetched_at_ms: fetched_at,
            },
            Some(_) => {
                fetch_one_provider(profile_dir.to_path_buf(), client.clone(), spec, test_base).await
            }
        };
        return Ok(UsageReport {
            providers: vec![usage],
            fetched_at_ms: now_ms(),
        });
    }

    // All signed-in accounts that expose remote quota reporting, sorted A -> Z.
    let mut specs: Vec<&'static ProviderSpec> = creds
        .iter()
        .filter(|(id, cred)| supports_remote_usage(id, cred))
        .filter_map(|(id, _)| resolve_provider(id))
        .collect();
    specs.sort_by(|a, b| {
        a.id.to_ascii_lowercase()
            .cmp(&b.id.to_ascii_lowercase())
            .then_with(|| a.id.cmp(b.id))
    });

    if specs.is_empty() {
        return Ok(UsageReport {
            providers: vec![],
            fetched_at_ms: fetched_at,
        });
    }

    let mut set = tokio::task::JoinSet::new();
    for (idx, spec) in specs.into_iter().enumerate() {
        let dir = profile_dir.to_path_buf();
        let http = client.clone();
        let base = test_base.clone();
        set.spawn(async move { (idx, fetch_one_provider(dir, http, spec, base).await) });
    }
    let mut results = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(pair) = joined {
            results.push(pair);
        }
    }
    results.sort_by_key(|(idx, _)| *idx);
    let providers = results.into_iter().map(|(_, item)| item).collect();
    Ok(UsageReport {
        providers,
        fetched_at_ms: now_ms(),
    })
}

async fn fetch_one_provider(
    profile_dir: PathBuf,
    client: Client,
    spec: &'static ProviderSpec,
    test_base: Option<String>,
) -> ProviderUsage {
    let fetched = now_ms();
    let cred =
        match AuthManager::ensure_fresh_credential(&profile_dir, &client, spec.id, None).await {
            Ok(Some(cred)) => cred,
            Ok(None) => {
                return ProviderUsage {
                    provider: spec.id.to_owned(),
                    provider_name: spec.name.to_owned(),
                    account: None,
                    plan: None,
                    status: "not_signed_in".into(),
                    error: Some(format!(
                        "Not signed in to {}. Use /login {} to connect an account.",
                        spec.name, spec.id
                    )),
                    credits: None,
                    windows: vec![],
                    breakdown: vec![],
                    fetched_at_ms: fetched,
                };
            }
            Err(err) => {
                let account = AuthStore::read(&profile_dir)
                    .ok()
                    .and_then(|map| map.get(spec.id).and_then(StoredCredential::account_hint));
                return ProviderUsage {
                    provider: spec.id.to_owned(),
                    provider_name: spec.name.to_owned(),
                    account,
                    plan: None,
                    status: "error".into(),
                    error: Some(format!("Authentication refresh failed: {err:#}")),
                    credits: None,
                    windows: vec![],
                    breakdown: vec![],
                    fetched_at_ms: fetched,
                };
            }
        };
    let account = cred.account_hint();
    let result = match spec.id {
        "anthropic" => fetch_anthropic(&client, &cred, test_base.as_deref(), fetched).await,
        "github-copilot" => fetch_copilot(&client, &cred, test_base.as_deref(), fetched).await,
        "google" => fetch_google(&client, &cred, test_base.as_deref(), fetched).await,
        "openai-codex" => fetch_codex(&client, &cred, test_base.as_deref(), fetched).await,
        "openrouter" => fetch_openrouter(&client, &cred, test_base.as_deref(), fetched).await,
        "vercel-gateway" => {
            fetch_vercel_gateway(&client, &cred, test_base.as_deref(), fetched).await
        }
        "xai" => fetch_xai(&client, &cred, test_base.as_deref(), fetched).await,
        _ => bail_unsupported(spec, account.clone(), fetched),
    };
    match result {
        Ok(mut usage) => {
            usage.provider = spec.id.to_owned();
            usage.provider_name = spec.name.to_owned();
            if usage.account.is_none() {
                usage.account = account;
            }
            usage.fetched_at_ms = now_ms();
            usage
        }
        Err(err) => ProviderUsage {
            provider: spec.id.to_owned(),
            provider_name: spec.name.to_owned(),
            account,
            plan: None,
            status: "error".into(),
            error: Some(format!("{err:#}")),
            credits: None,
            windows: vec![],
            breakdown: vec![],
            fetched_at_ms: now_ms(),
        },
    }
}

fn bail_unsupported(
    spec: &ProviderSpec,
    account: Option<String>,
    fetched_at_ms: i64,
) -> Result<ProviderUsage> {
    Ok(ProviderUsage {
        provider: spec.id.to_owned(),
        provider_name: spec.name.to_owned(),
        account,
        plan: None,
        status: "unsupported".into(),
        error: Some("Remote quota reporting is not supported for this provider.".into()),
        credits: None,
        windows: vec![],
        breakdown: vec![],
        fetched_at_ms,
    })
}

async fn get_json(client: &Client, url: &str, headers: HeaderMap) -> Result<Value> {
    const RETRY_DELAYS_MS: [u64; 2] = [250, 600];
    let mut last_err: Option<anyhow::Error> = None;
    for next_delay_ms in RETRY_DELAYS_MS
        .iter()
        .copied()
        .map(Some)
        .chain(std::iter::once(None))
    {
        match client
            .get(url)
            .headers(headers.clone())
            .timeout(FETCH_TIMEOUT)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if matches!(status.as_u16(), 408 | 500..=599)
                    && let Some(delay_ms) = next_delay_ms
                {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    continue;
                }
                let bytes = match resp.bytes().await {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        let retryable = err.is_connect()
                            || err.is_timeout()
                            || err.is_body()
                            || err.is_request();
                        last_err =
                            Some(anyhow::Error::new(err).context("failed to read response body"));
                        if retryable && let Some(delay_ms) = next_delay_ms {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            continue;
                        }
                        break;
                    }
                };
                if bytes.len() > MAX_BODY_BYTES {
                    bail!("usage response exceeded size limit");
                }
                if !status.is_success() {
                    let code = status.as_u16();
                    if code == 401 || code == 403 {
                        bail!("unauthorized ({code}) · sign in again with /login");
                    }
                    if code == 429 {
                        bail!("rate limited (429) · try again shortly");
                    }
                    bail!("HTTP {code}");
                }
                return serde_json::from_slice(&bytes).context("invalid JSON response");
            }
            Err(err) => {
                let retryable = !err.is_builder()
                    && !err.is_redirect()
                    && (err.is_connect() || err.is_timeout() || err.is_body() || err.is_request());
                last_err = Some(anyhow::Error::new(err).context("request failed"));
                if retryable && let Some(delay_ms) = next_delay_ms {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    continue;
                }
                break;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("request failed")))
}

fn bearer_headers(token: &str) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).context("invalid auth header")?,
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(USER_AGENT, HeaderValue::from_static("xh"));
    Ok(headers)
}

async fn fetch_google(
    client: &Client,
    cred: &StoredCredential,
    test_base: Option<&str>,
    now: i64,
) -> Result<ProviderUsage> {
    let StoredCredential::Oauth { access, .. } = cred else {
        bail!("Google OAuth account required");
    };
    let url = match test_base {
        Some(base) => format!("{base}/google/v1alpha:getUsagePerUserQuota"),
        None => "https://generativelanguage.googleapis.com/v1alpha:getUsagePerUserQuota".into(),
    };
    let headers = bearer_headers(access)?;
    let root = get_json(client, &url, headers).await?;
    parse_google_usage(&root, now)
}

fn parse_google_usage(root: &Value, now: i64) -> Result<ProviderUsage> {
    let obj = root.as_object().context("invalid Google usage response")?;
    let remaining = obj
        .get("remainingPercentage")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
        .context("missing remainingPercentage")?;
    let used = ((100.0 - remaining).clamp(0.0, 100.0) * 1_000_000.0).round() / 1_000_000.0;
    let resets_at_ms = obj
        .get("resetTime")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms);

    let mut breakdown = Vec::new();
    if let Some(items) = obj.get("modelUsages").and_then(Value::as_array) {
        let mut pairs: Vec<(String, f64)> = items
            .iter()
            .filter_map(|item| {
                let id = item.get("modelId")?.as_str()?.trim();
                if id.is_empty() {
                    return None;
                }
                let pct = item
                    .get("usedPercentage")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
                    return None;
                }
                Some((id.to_owned(), pct))
            })
            .collect();
        pairs.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        for (model_id, pct) in pairs.into_iter().take(12) {
            breakdown.push(UsageBreakdown {
                label: model_id,
                value: format_percent(pct),
            });
        }
    }

    Ok(ProviderUsage {
        provider: "google".into(),
        provider_name: "Google (AI Plan & Gemini)".into(),
        account: None,
        plan: Some("Google AI Plan".into()),
        status: "ok".into(),
        error: None,
        credits: None,
        windows: vec![UsageWindow {
            label: "Monthly allowance".into(),
            used_percent: Some(used),
            remaining_percent: Some(remaining),
            detail: None,
            resets_at_ms,
            limit_reached: remaining <= 0.0,
        }],
        breakdown,
        fetched_at_ms: now,
    })
}

async fn fetch_codex(
    client: &Client,
    cred: &StoredCredential,
    test_base: Option<&str>,
    now: i64,
) -> Result<ProviderUsage> {
    let StoredCredential::Oauth {
        access, account_id, ..
    } = cred
    else {
        bail!("OpenAI Codex OAuth account required");
    };
    let url = match test_base {
        Some(base) => format!("{base}/openai-codex/backend-api/wham/usage"),
        None => "https://chatgpt.com/backend-api/wham/usage".into(),
    };
    let mut headers = bearer_headers(access)?;
    if let Some(acct) = account_id.as_deref().filter(|s| !s.is_empty())
        && let Ok(hv) = HeaderValue::from_str(acct)
    {
        headers.insert("chatgpt-account-id", hv);
    }
    let root = get_json(client, &url, headers).await?;
    parse_codex_usage(&root, now)
}

fn parse_codex_window(val: &Value, default_label: &str, now: i64) -> Option<UsageWindow> {
    let obj = val.as_object()?;
    let used = obj.get("used_percent")?.as_f64()?;
    if !used.is_finite() || used < 0.0 {
        return None;
    }
    let secs = obj
        .get("limit_window_seconds")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let label = if secs > 0 {
        format_window_duration(secs)
    } else {
        default_label.to_owned()
    };
    let resets_at_ms = obj
        .get("reset_at")
        .and_then(Value::as_f64)
        .map(|s| (s * 1000.0) as i64)
        .or_else(|| {
            obj.get("reset_after_seconds")
                .and_then(Value::as_f64)
                .map(|after| now + (after * 1000.0) as i64)
        });
    let remaining = (100.0 - used).clamp(0.0, 100.0);
    Some(UsageWindow {
        label,
        used_percent: Some(used),
        remaining_percent: Some(remaining),
        detail: None,
        resets_at_ms,
        limit_reached: used >= 100.0,
    })
}

fn parse_codex_usage(root: &Value, now: i64) -> Result<ProviderUsage> {
    let obj = root.as_object().context("invalid Codex usage response")?;
    let plan = obj
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut windows = Vec::new();
    if let Some(rl) = obj.get("rate_limit").and_then(Value::as_object) {
        let reached = rl
            .get("limit_reached")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(mut w) = rl
            .get("primary_window")
            .and_then(|v| parse_codex_window(v, "5h limit", now))
        {
            w.limit_reached |= reached;
            windows.push(w);
        }
        if let Some(mut w) = rl
            .get("secondary_window")
            .and_then(|v| parse_codex_window(v, "Weekly limit", now))
        {
            w.limit_reached |= reached;
            windows.push(w);
        }
    }
    if let Some(cr) = obj.get("code_review_rate_limit").and_then(Value::as_object)
        && let Some(mut w) = cr
            .get("primary_window")
            .and_then(|v| parse_codex_window(v, "Code review", now))
    {
        w.label = format!("Code review ({})", w.label);
        windows.push(w);
    }
    if let Some(extras) = obj.get("additional_rate_limits").and_then(Value::as_array) {
        for extra in extras.iter().take(6) {
            let name = extra
                .get("limit_name")
                .and_then(Value::as_str)
                .unwrap_or("Limit");
            if let Some(rl) = extra.get("rate_limit").and_then(Value::as_object)
                && let Some(mut w) = rl
                    .get("primary_window")
                    .and_then(|v| parse_codex_window(v, name, now))
            {
                w.label = format!("{name} ({})", w.label);
                windows.push(w);
            }
        }
    }

    let credits = obj.get("credits").and_then(Value::as_object).and_then(|c| {
        if c.get("unlimited").and_then(Value::as_bool).unwrap_or(false) {
            return Some("Unlimited credits".into());
        }
        if let Some(bal) = c.get("balance") {
            let text = match bal {
                Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            if let Some(text) = text {
                return Some(format!("Balance: {text}"));
            }
        }
        None
    });

    Ok(ProviderUsage {
        provider: "openai-codex".into(),
        provider_name: "OpenAI Codex (ChatGPT Plus/Pro)".into(),
        account: None,
        plan,
        status: "ok".into(),
        error: None,
        credits,
        windows,
        breakdown: vec![],
        fetched_at_ms: now,
    })
}

async fn fetch_anthropic(
    client: &Client,
    cred: &StoredCredential,
    test_base: Option<&str>,
    now: i64,
) -> Result<ProviderUsage> {
    let StoredCredential::Oauth { access, .. } = cred else {
        bail!("Anthropic OAuth account required");
    };
    let url = match test_base {
        Some(base) => format!("{base}/anthropic/api/oauth/usage"),
        None => "https://api.anthropic.com/api/oauth/usage".into(),
    };
    let mut headers = bearer_headers(access)?;
    headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("oauth-2025-04-20"),
    );
    headers.insert(USER_AGENT, HeaderValue::from_static("claude-code/2.1.75"));
    let root = get_json(client, &url, headers).await?;
    parse_anthropic_usage(&root, now)
}

fn parse_anthropic_window(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    label: &str,
) -> Option<UsageWindow> {
    let entry = obj.get(key)?.as_object()?;
    let used = entry.get("utilization")?.as_f64()?;
    if !used.is_finite() || used < 0.0 {
        return None;
    }
    let resets_at_ms = entry
        .get("resets_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms);
    let remaining = (100.0 - used).clamp(0.0, 100.0);
    Some(UsageWindow {
        label: label.into(),
        used_percent: Some(used),
        remaining_percent: Some(remaining),
        detail: None,
        resets_at_ms,
        limit_reached: used >= 100.0,
    })
}

fn parse_anthropic_usage(root: &Value, now: i64) -> Result<ProviderUsage> {
    let obj = root
        .as_object()
        .context("invalid Anthropic usage response")?;
    let mut windows = Vec::new();
    for (key, label) in [
        ("five_hour", "5h session"),
        ("seven_day", "Weekly (all models)"),
        ("seven_day_opus", "Weekly (Opus)"),
        ("seven_day_sonnet", "Weekly (Sonnet)"),
    ] {
        if let Some(w) = parse_anthropic_window(obj, key, label) {
            windows.push(w);
        }
    }
    let credits = obj
        .get("extra_usage")
        .and_then(Value::as_object)
        .and_then(|extra| {
            if !extra
                .get("is_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return None;
            }
            let used = extra.get("used_credits").and_then(Value::as_f64);
            let limit = extra.get("monthly_limit").and_then(Value::as_f64);
            match (used, limit) {
                (Some(u), Some(l)) => Some(format!(
                    "Extra usage: ${:.2} / ${:.2}",
                    u / 100.0,
                    l / 100.0
                )),
                (Some(u), None) => Some(format!("Extra usage: ${:.2}", u / 100.0)),
                _ => None,
            }
        });
    Ok(ProviderUsage {
        provider: "anthropic".into(),
        provider_name: "Anthropic (Claude Pro/Max)".into(),
        account: None,
        plan: Some("Claude Pro/Max".into()),
        status: "ok".into(),
        error: None,
        credits,
        windows,
        breakdown: vec![],
        fetched_at_ms: now,
    })
}

async fn fetch_copilot(
    client: &Client,
    cred: &StoredCredential,
    test_base: Option<&str>,
    now: i64,
) -> Result<ProviderUsage> {
    let StoredCredential::Oauth {
        refresh,
        access,
        enterprise_domain,
        ..
    } = cred
    else {
        bail!("GitHub Copilot OAuth account required");
    };
    let github_token = if !refresh.is_empty() {
        refresh.as_str()
    } else {
        access.as_str()
    };
    let url = match test_base {
        Some(base) => format!("{base}/github-copilot/copilot_internal/user"),
        None => match enterprise_domain.as_deref().filter(|d| !d.is_empty()) {
            Some(domain) => format!("https://api.{domain}/copilot_internal/user"),
            None => "https://api.github.com/copilot_internal/user".into(),
        },
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("token {github_token}")).context("invalid auth header")?,
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static("GitHubCopilotChat/0.26.7"),
    );
    headers.insert("editor-version", HeaderValue::from_static("vscode/1.99.0"));
    headers.insert(
        "editor-plugin-version",
        HeaderValue::from_static("copilot-chat/0.26.7"),
    );
    headers.insert(
        "x-github-api-version",
        HeaderValue::from_static("2025-04-01"),
    );
    let root = get_json(client, &url, headers).await?;
    parse_copilot_usage(&root, now)
}

fn parse_copilot_usage(root: &Value, now: i64) -> Result<ProviderUsage> {
    let obj = root
        .as_object()
        .context("invalid GitHub Copilot usage response")?;
    let plan = obj
        .get("copilot_plan")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let resets_at_ms = obj
        .get("quota_reset_date_utc")
        .or_else(|| obj.get("quota_reset_date"))
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_or_date_ms);

    let mut windows = Vec::new();
    if let Some(snaps) = obj.get("quota_snapshots").and_then(Value::as_object) {
        for (key, label) in [
            ("premium_interactions", "Premium requests"),
            ("chat", "Chat"),
            ("completions", "Completions"),
        ] {
            let Some(snap) = snaps.get(key).and_then(Value::as_object) else {
                continue;
            };
            let unlimited = snap
                .get("unlimited")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if unlimited {
                windows.push(UsageWindow {
                    label: label.into(),
                    used_percent: Some(0.0),
                    remaining_percent: Some(100.0),
                    detail: Some("Unlimited".into()),
                    resets_at_ms,
                    limit_reached: false,
                });
                continue;
            }
            let remaining_pct = snap.get("percent_remaining").and_then(Value::as_f64);
            let entitlement = snap.get("entitlement").and_then(Value::as_i64);
            let remaining = snap.get("remaining").and_then(Value::as_i64);
            let used_pct = remaining_pct
                .map(|r| (100.0 - r).clamp(0.0, 100.0))
                .or_else(|| match (entitlement, remaining) {
                    (Some(e), Some(r)) if e > 0 => {
                        Some(((e - r).max(0) as f64 / e as f64 * 100.0).clamp(0.0, 100.0))
                    }
                    _ => None,
                });
            let rem_pct = remaining_pct.or_else(|| used_pct.map(|u| (100.0 - u).clamp(0.0, 100.0)));
            let detail = match (remaining, entitlement) {
                (Some(r), Some(e)) if e > 0 => Some(format!("{r} / {e} left")),
                _ => None,
            };
            windows.push(UsageWindow {
                label: label.into(),
                used_percent: used_pct,
                remaining_percent: rem_pct,
                detail,
                resets_at_ms,
                limit_reached: rem_pct.is_some_and(|r| r <= 0.0),
            });
        }
    }

    Ok(ProviderUsage {
        provider: "github-copilot".into(),
        provider_name: "GitHub Copilot".into(),
        account: None,
        plan,
        status: "ok".into(),
        error: None,
        credits: None,
        windows,
        breakdown: vec![],
        fetched_at_ms: now,
    })
}

async fn fetch_xai(
    client: &Client,
    cred: &StoredCredential,
    test_base: Option<&str>,
    now: i64,
) -> Result<ProviderUsage> {
    let StoredCredential::Oauth {
        access, account_id, ..
    } = cred
    else {
        bail!("xAI OAuth account required");
    };
    let billing_url = match test_base {
        Some(base) => format!("{base}/xai/v1/billing?format=credits"),
        None => "https://cli-chat-proxy.grok.com/v1/billing?format=credits".into(),
    };
    let mut headers = bearer_headers(access)?;
    if let Some(uid) = account_id.as_deref().filter(|s| !s.is_empty())
        && let Ok(hv) = HeaderValue::from_str(uid)
    {
        headers.insert("x-userid", hv);
    }
    let root = get_json(client, &billing_url, headers).await?;
    parse_xai_usage(&root, now)
}

fn parse_xai_usage(root: &Value, now: i64) -> Result<ProviderUsage> {
    let obj = root.as_object().context("invalid xAI usage response")?;
    let Some(config) = obj.get("config").and_then(Value::as_object) else {
        return Ok(ProviderUsage {
            provider: "xai".into(),
            provider_name: "xAI (Grok)".into(),
            account: None,
            plan: None,
            status: "ok".into(),
            error: None,
            credits: None,
            windows: vec![],
            breakdown: vec![],
            fetched_at_ms: now,
        });
    };
    let mut used = config.get("creditUsagePercent").and_then(Value::as_f64);
    let mut period_label = "Plan allowance".to_owned();
    let mut resets_at_ms = None;
    if let Some(period) = config.get("currentPeriod").and_then(Value::as_object) {
        if let Some(t) = period.get("type").and_then(Value::as_str) {
            if t.ends_with("_WEEKLY") {
                period_label = "Weekly allowance".into();
            } else if t.ends_with("_MONTHLY") {
                period_label = "Monthly allowance".into();
            }
        }
        resets_at_ms = period
            .get("end")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms);
    }
    if used.is_none()
        && let (Some(limit), Some(spent)) = (
            config.get("monthlyLimit").and_then(Value::as_f64),
            config.get("used").and_then(Value::as_f64),
        )
        && limit > 0.0
    {
        used = Some((spent.max(0.0) * 100.0 / limit).min(100.0));
        period_label = "Monthly allowance".into();
    }
    if resets_at_ms.is_none() {
        resets_at_ms = config
            .get("billingPeriodEnd")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms);
    }
    let mut windows = Vec::new();
    if let Some(u) = used.filter(|v| v.is_finite() && *v >= 0.0) {
        windows.push(UsageWindow {
            label: period_label,
            used_percent: Some(u),
            remaining_percent: Some((100.0 - u).clamp(0.0, 100.0)),
            detail: None,
            resets_at_ms,
            limit_reached: u >= 100.0,
        });
    }
    let mut breakdown = Vec::new();
    if let Some(items) = config.get("productUsage").and_then(Value::as_array) {
        for item in items.iter().take(12) {
            let Some(raw) = item.get("product").and_then(Value::as_str) else {
                continue;
            };
            let bare = raw.strip_prefix("PRODUCT_").unwrap_or(raw);
            if bare.is_empty() || bare == "UNSPECIFIED" {
                continue;
            }
            let name = bare.replace('_', " ").to_ascii_lowercase();
            let pct = item
                .get("usagePercent")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            breakdown.push(UsageBreakdown {
                label: name,
                value: format_percent(pct),
            });
        }
    }
    let mut credit_parts = Vec::new();
    if let Some(prepaid) = config.get("prepaidBalance").and_then(Value::as_i64)
        && prepaid > 0
    {
        credit_parts.push(format!("Prepaid: ${:.2}", prepaid as f64 / 100.0));
    }
    if let (Some(od_used), Some(od_cap)) = (
        config.get("onDemandUsed").and_then(Value::as_i64),
        config.get("onDemandCap").and_then(Value::as_i64),
    ) && od_cap > 0
    {
        credit_parts.push(format!(
            "On-demand: ${:.2} / ${:.2}",
            od_used as f64 / 100.0,
            od_cap as f64 / 100.0
        ));
    }
    Ok(ProviderUsage {
        provider: "xai".into(),
        provider_name: "xAI (Grok)".into(),
        account: None,
        plan: Some("Grok".into()),
        status: "ok".into(),
        error: None,
        credits: (!credit_parts.is_empty()).then(|| credit_parts.join(" · ")),
        windows,
        breakdown,
        fetched_at_ms: now,
    })
}

async fn fetch_vercel_gateway(
    client: &Client,
    cred: &StoredCredential,
    test_base: Option<&str>,
    now: i64,
) -> Result<ProviderUsage> {
    let StoredCredential::Oauth { access, .. } = cred else {
        bail!("Vercel AI Gateway OAuth account required");
    };
    let url = match test_base {
        Some(base) => format!("{base}/vercel-gateway/coding-agent/v1/credits"),
        None => "https://ai-gateway.vercel.sh/coding-agent/v1/credits".into(),
    };
    let headers = bearer_headers(access)?;
    let root = get_json(client, &url, headers).await?;
    parse_vercel_gateway_usage(&root, now)
}

fn parse_decimal_field(obj: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    match obj.get(key)? {
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        _ => None,
    }
}

fn parse_vercel_gateway_usage(root: &Value, now: i64) -> Result<ProviderUsage> {
    let obj = root
        .as_object()
        .context("invalid Vercel Gateway credits response")?;
    let mut windows = Vec::new();
    let mut credits = None;
    if let Some(tp) = obj.get("token_pass").and_then(Value::as_object) {
        let granted = parse_decimal_field(tp, "granted");
        let remaining = parse_decimal_field(tp, "remaining");
        let resets_at_ms = tp
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms);
        if let (Some(g), Some(r)) = (granted, remaining)
            && g > 0.0
        {
            let rem_pct = (r.max(0.0) / g * 100.0).clamp(0.0, 100.0);
            let used_pct = (100.0 - rem_pct).clamp(0.0, 100.0);
            windows.push(UsageWindow {
                label: "Monthly Token Pass".into(),
                used_percent: Some(used_pct),
                remaining_percent: Some(rem_pct),
                detail: Some(format!("${:.2} left of ${:.2}", r.max(0.0), g)),
                resets_at_ms,
                limit_reached: r <= 0.0,
            });
            credits = Some(format!("${:.2} / ${:.2} left", r.max(0.0), g));
        }
        if let Some(w) = tp.get("window").and_then(Value::as_object)
            && let (Some(used), Some(limit)) = (
                parse_decimal_field(w, "used"),
                parse_decimal_field(w, "limit"),
            )
            && limit > 0.0
        {
            let used_pct = (used.max(0.0) / limit * 100.0).clamp(0.0, 100.0);
            let rem_pct = (100.0 - used_pct).clamp(0.0, 100.0);
            let w_reset = w
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_ms);
            windows.push(UsageWindow {
                label: "5h window".into(),
                used_percent: Some(used_pct),
                remaining_percent: Some(rem_pct),
                detail: Some(format!("${:.2} / ${:.2}", used.max(0.0), limit)),
                resets_at_ms: w_reset,
                limit_reached: used >= limit,
            });
        }
    }
    Ok(ProviderUsage {
        provider: "vercel-gateway".into(),
        provider_name: "Vercel AI Gateway".into(),
        account: None,
        plan: Some("Token Pass".into()),
        status: "ok".into(),
        error: None,
        credits,
        windows,
        breakdown: vec![],
        fetched_at_ms: now,
    })
}

async fn fetch_openrouter(
    client: &Client,
    cred: &StoredCredential,
    test_base: Option<&str>,
    now: i64,
) -> Result<ProviderUsage> {
    let token = match cred {
        StoredCredential::ApiKey { key, .. } => key.as_str(),
        StoredCredential::Oauth { access, .. } => access.as_str(),
    };
    let url = match test_base {
        Some(base) => format!("{base}/openrouter/api/v1/auth/key"),
        None => "https://openrouter.ai/api/v1/auth/key".into(),
    };
    let headers = bearer_headers(token)?;
    let root = get_json(client, &url, headers).await?;
    parse_openrouter_usage(&root, now)
}

fn parse_openrouter_usage(root: &Value, now: i64) -> Result<ProviderUsage> {
    let data = root
        .get("data")
        .and_then(Value::as_object)
        .context("invalid OpenRouter key response")?;
    let usage = data.get("usage").and_then(Value::as_f64).unwrap_or(0.0);
    let limit = data.get("limit").and_then(Value::as_f64);
    let remaining = data.get("limit_remaining").and_then(Value::as_f64);
    let free = data
        .get("is_free_tier")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut windows = Vec::new();
    if let Some(lim) = limit.filter(|l| l.is_finite() && *l > 0.0) {
        let used_pct = (usage.max(0.0) / lim * 100.0).clamp(0.0, 100.0);
        let rem = remaining.unwrap_or((lim - usage).max(0.0)).max(0.0);
        let rem_pct = (rem / lim * 100.0).clamp(0.0, 100.0);
        windows.push(UsageWindow {
            label: "Credit limit".into(),
            used_percent: Some(used_pct),
            remaining_percent: Some(rem_pct),
            detail: Some(format!("${rem:.2} left of ${lim:.2}")),
            resets_at_ms: None,
            limit_reached: rem <= 0.0,
        });
    }
    let credits = Some(match (limit, remaining) {
        (Some(lim), Some(rem)) => format!("Used ${usage:.2} · ${rem:.2} left of ${lim:.2}"),
        _ => format!("Used ${usage:.2} (no key limit)"),
    });
    Ok(ProviderUsage {
        provider: "openrouter".into(),
        provider_name: "OpenRouter".into(),
        account: None,
        plan: Some(if free { "Free tier" } else { "Paid" }.into()),
        status: "ok".into(),
        error: None,
        credits,
        windows,
        breakdown: vec![],
        fetched_at_ms: now,
    })
}

pub(crate) fn format_percent(value: f64) -> String {
    if !value.is_finite() || value < 0.0 {
        return "-".into();
    }
    if value == 0.0 {
        return "0%".into();
    }
    if value >= 100.0 {
        return format!("{:.0}%", value.round());
    }
    if value < 0.05 {
        return "<0.1%".into();
    }
    if value >= 99.95 {
        return "99.9%".into();
    }
    let tenths = (value * 10.0).round() as u64;
    let whole = tenths / 10;
    let frac = tenths % 10;
    if frac == 0 {
        format!("{whole}%")
    } else {
        format!("{whole}.{frac}%")
    }
}

pub(crate) fn format_reset_relative(resets_at_ms: i64, now: i64) -> String {
    let diff_ms = resets_at_ms - now;
    if diff_ms <= 0 {
        return "resets soon".into();
    }
    let total_mins = (diff_ms + 59_999) / 60_000;
    let days = total_mins / (60 * 24);
    let hours = (total_mins % (60 * 24)) / 60;
    let mins = total_mins % 60;
    if days > 0 {
        if hours > 0 {
            format!("resets in {days}d {hours}h")
        } else {
            format!("resets in {days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("resets in {hours}h {mins}m")
        } else {
            format!("resets in {hours}h")
        }
    } else {
        format!("resets in {mins}m")
    }
}

pub(crate) fn format_bar(used_percent: f64, width: usize) -> String {
    let clamped = used_percent.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

fn format_window_duration(secs: i64) -> String {
    if secs >= 6 * 86_400 {
        let days = (secs + 43_200) / 86_400;
        if days == 7 {
            "Weekly limit".into()
        } else {
            format!("{days}d limit")
        }
    } else if secs >= 3600 {
        let hours = (secs + 1800) / 3600;
        format!("{hours}h limit")
    } else {
        let mins = (secs + 30) / 60;
        format!("{mins}m limit")
    }
}

/// Format a `UsageReport` as clean plain text for CLI (`xh usage [provider]`).
pub(crate) fn format_cli_report(report: &UsageReport) -> String {
    let now = now_ms();
    if report.providers.is_empty() {
        return "No signed-in accounts with remote quota reporting. Use `xh login` to connect an account.\n"
            .into();
    }
    let mut out = String::new();
    for (idx, p) in report.providers.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!("[{}] {}", p.provider, p.provider_name));
        if let Some(plan) = &p.plan {
            out.push_str(&format!(" · {plan}"));
        }
        if let Some(acct) = &p.account {
            out.push_str(&format!(" · {acct}"));
        }
        out.push('\n');
        if p.status != "ok" {
            let msg = p.error.as_deref().unwrap_or(&p.status);
            out.push_str(&format!("  ! {msg}\n"));
            continue;
        }
        if let Some(credits) = &p.credits {
            out.push_str(&format!("  Credits: {credits}\n"));
        }
        if p.windows.is_empty() && p.credits.is_none() {
            out.push_str("  No active quota windows reported.\n");
        }
        for w in &p.windows {
            out.push_str(&format!("  {:<22} ", w.label));
            if let Some(used) = w.used_percent {
                let rem = w
                    .remaining_percent
                    .unwrap_or_else(|| (100.0 - used).clamp(0.0, 100.0));
                out.push_str(&format!(
                    "{}  {} used ({} left)",
                    format_bar(used, 12),
                    format_percent(used),
                    format_percent(rem),
                ));
            }
            if let Some(detail) = &w.detail {
                out.push_str(&format!(" · {detail}"));
            }
            if let Some(reset) = w.resets_at_ms {
                out.push_str(&format!(" · {}", format_reset_relative(reset, now)));
            }
            if w.limit_reached {
                out.push_str(" · LIMIT REACHED");
            }
            out.push('\n');
        }
        if !p.breakdown.is_empty() {
            out.push_str("  Breakdown: ");
            let parts: Vec<String> = p
                .breakdown
                .iter()
                .map(|b| format!("{} {}", b.label, b.value))
                .collect();
            out.push_str(&parts.join(" · "));
            out.push('\n');
        }
    }
    out
}

fn civil_day(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub(crate) fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't') {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    if hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let mut pos = 19;
    let mut millis: i64 = 0;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        let frac = &s[frac_start..pos];
        if frac.is_empty() {
            return None;
        }
        let mut scale = 100i64;
        for b in frac.bytes().take(3) {
            millis += i64::from(b - b'0') * scale;
            scale /= 10;
        }
    }
    let offset_secs: i64 = match bytes.get(pos) {
        Some(b'Z' | b'z') if pos + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            let tz = &s[pos + 1..];
            if tz.len() != 5 || tz.as_bytes()[2] != b':' {
                return None;
            }
            let th: i64 = tz[0..2].parse().ok()?;
            let tm: i64 = tz[3..5].parse().ok()?;
            let secs = th * 3600 + tm * 60;
            if *sign == b'+' { secs } else { -secs }
        }
        _ => return None,
    };
    let days = civil_day(year, month, day);
    let total_secs = days * 86_400 + hour * 3600 + min * 60 + sec - offset_secs;
    Some(total_secs * 1000 + millis)
}

fn parse_rfc3339_or_date_ms(raw: &str) -> Option<i64> {
    if let Some(ms) = parse_rfc3339_ms(raw) {
        return Some(ms);
    }
    let s = raw.trim();
    if s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' {
        let year: i64 = s[0..4].parse().ok()?;
        let month: i64 = s[5..7].parse().ok()?;
        let day: i64 = s[8..10].parse().ok()?;
        if (1..=12).contains(&month) && (1..=31).contains(&day) {
            return Some(civil_day(year, month, day) * 86_400_000);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn oauth(access: &str, refresh: &str) -> StoredCredential {
        StoredCredential::Oauth {
            access: access.into(),
            refresh: refresh.into(),
            expires: i64::MAX / 2,
            account_id: Some("acct-1".into()),
            email: Some("dev@example.com".into()),
            client_id: None,
            enterprise_domain: None,
            issuer: None,
            base_url: None,
            dpop_key: None,
            dpop_nonce: None,
            available_models: vec![],
        }
    }

    #[test]
    fn parses_all_provider_usage_payloads() {
        let now = 1_800_000_000_000i64;
        let google = parse_google_usage(
            &json!({
                "remainingPercentage": 87.5,
                "resetTime": "2027-01-01T00:00:00Z",
                "modelUsages": [
                    { "modelId": "gemini-4-flash", "usedPercentage": 2.5 },
                    { "modelId": "gemini-4-neon", "usedPercentage": 10.0 }
                ]
            }),
            now,
        )
        .unwrap();
        assert_eq!(google.windows.len(), 1);
        assert_eq!(google.windows[0].used_percent, Some(12.5));
        assert_eq!(google.windows[0].remaining_percent, Some(87.5));
        assert_eq!(google.breakdown[0].label, "gemini-4-neon");
        assert_eq!(google.breakdown[0].value, "10%");

        let codex = parse_codex_usage(
            &json!({
                "plan_type": "plus",
                "rate_limit": {
                    "limit_reached": false,
                    "primary_window": { "used_percent": 35.0, "limit_window_seconds": 18000, "reset_after_seconds": 3600 },
                    "secondary_window": { "used_percent": 12.0, "limit_window_seconds": 604800, "reset_after_seconds": 86400 }
                },
                "credits": { "has_credits": true, "unlimited": false, "balance": "$12.50" }
            }),
            now,
        )
        .unwrap();
        assert_eq!(codex.plan.as_deref(), Some("plus"));
        assert_eq!(codex.windows.len(), 2);
        assert_eq!(codex.windows[0].label, "5h limit");
        assert_eq!(codex.windows[1].label, "Weekly limit");
        assert_eq!(codex.credits.as_deref(), Some("Balance: $12.50"));

        let claude = parse_anthropic_usage(
            &json!({
                "five_hour": { "utilization": 42.0, "resets_at": "2027-01-01T05:00:00Z" },
                "seven_day": { "utilization": 18.5, "resets_at": "2027-01-07T00:00:00Z" },
                "extra_usage": { "is_enabled": true, "used_credits": 250, "monthly_limit": 2000 }
            }),
            now,
        )
        .unwrap();
        assert_eq!(claude.windows.len(), 2);
        assert_eq!(
            claude.credits.as_deref(),
            Some("Extra usage: $2.50 / $20.00")
        );

        let copilot = parse_copilot_usage(
            &json!({
                "copilot_plan": "individual",
                "quota_reset_date_utc": "2027-02-01T00:00:00Z",
                "quota_snapshots": {
                    "premium_interactions": { "entitlement": 300, "remaining": 180, "percent_remaining": 60.0, "unlimited": false },
                    "chat": { "unlimited": true }
                }
            }),
            now,
        )
        .unwrap();
        assert_eq!(copilot.plan.as_deref(), Some("individual"));
        assert_eq!(copilot.windows.len(), 2);
        assert_eq!(copilot.windows[0].detail.as_deref(), Some("180 / 300 left"));
        assert_eq!(copilot.windows[1].detail.as_deref(), Some("Unlimited"));

        let grok = parse_xai_usage(
            &json!({
                "config": {
                    "creditUsagePercent": 22.0,
                    "currentPeriod": { "type": "PERIOD_MONTHLY", "end": "2027-01-01T00:00:00Z" },
                    "productUsage": [{ "product": "PRODUCT_GROK_BUILD", "usagePercent": 15.0 }],
                    "prepaidBalance": 500
                }
            }),
            now,
        )
        .unwrap();
        assert_eq!(grok.windows[0].label, "Monthly allowance");
        assert_eq!(grok.breakdown[0].label, "grok build");
        assert_eq!(grok.credits.as_deref(), Some("Prepaid: $5.00"));

        let vercel = parse_vercel_gateway_usage(
            &json!({
                "token_pass": {
                    "granted": "5.00",
                    "remaining": "3.75",
                    "resets_at": "2027-02-01T00:00:00Z",
                    "window": { "limit": "1.00", "used": "0.25", "resets_at": "2027-01-01T05:00:00Z" }
                }
            }),
            now,
        )
        .unwrap();
        assert_eq!(vercel.windows.len(), 2);
        assert_eq!(
            vercel.windows[0].detail.as_deref(),
            Some("$3.75 left of $5.00")
        );

        let or = parse_openrouter_usage(
            &json!({ "data": { "usage": 4.0, "limit": 10.0, "limit_remaining": 6.0, "is_free_tier": false } }),
            now,
        )
        .unwrap();
        assert_eq!(or.windows[0].used_percent, Some(40.0));
        assert_eq!(or.windows[0].remaining_percent, Some(60.0));
    }

    #[tokio::test]
    async fn fetch_usage_queries_only_signed_in_quota_accounts_and_filters_by_provider() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let body = if path.contains("getUsagePerUserQuota") {
                        json!({"remainingPercentage": 75.0, "resetTime": "2027-01-01T00:00:00Z"})
                            .to_string()
                    } else if path.contains("wham/usage") {
                        json!({"plan_type": "pro", "rate_limit": {"primary_window": {"used_percent": 10.0, "limit_window_seconds": 18000}}}).to_string()
                    } else {
                        "{}".into()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        // Custom models.json aggregator (`magpie`) + API-key-only provider (`deepseek`) must be ignored in `/usage` all!
        std::fs::write(
            dir.path().join("models.json"),
            r#"{"providers":{"magpie":{"base_url":"http://127.0.0.1:9999/v1","model_metadata":{"m1":{}}}}}"#,
        )
        .unwrap();
        AuthStore::mutate(dir.path(), |map| {
            map.insert("google".into(), oauth("g-tok", "g-ref"));
            map.insert("openai-codex".into(), oauth("c-tok", "c-ref"));
            map.insert(
                "deepseek".into(),
                StoredCredential::ApiKey {
                    key: "sk-ds".into(),
                    env: BTreeMap::new(),
                },
            );
            Ok(())
        })
        .unwrap();

        let client = Client::new();
        let base = Some(format!("http://{addr}"));
        let all = fetch_usage_with_base(dir.path(), &client, None, base.clone())
            .await
            .unwrap();
        let ids: Vec<_> = all.providers.iter().map(|p| p.provider.as_str()).collect();
        assert_eq!(ids, vec!["google", "openai-codex"]);
        assert_eq!(all.providers[0].status, "ok");
        assert_eq!(all.providers[0].windows[0].remaining_percent, Some(75.0));
        assert_eq!(all.providers[1].status, "ok");
        assert_eq!(all.providers[1].plan.as_deref(), Some("pro"));

        // Single-provider lookup via alias (`codex` -> `openai-codex`).
        let one = fetch_usage_with_base(dir.path(), &client, Some("codex"), base.clone())
            .await
            .unwrap();
        assert_eq!(one.providers.len(), 1);
        assert_eq!(one.providers[0].provider, "openai-codex");
        assert_eq!(one.providers[0].status, "ok");

        // Requesting an unsigned-in provider returns `not_signed_in`.
        let unsigned = fetch_usage_with_base(dir.path(), &client, Some("anthropic"), base.clone())
            .await
            .unwrap();
        assert_eq!(unsigned.providers[0].status, "not_signed_in");

        // Requesting an API-key-only provider returns `unsupported`.
        let unsup = fetch_usage_with_base(dir.path(), &client, Some("deepseek"), base)
            .await
            .unwrap();
        assert_eq!(unsup.providers[0].status, "unsupported");

        server.abort();
    }
}
