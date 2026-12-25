//! PKCE, URL/form helpers, JWT payload decoding, and loopback test URL validation.
use anyhow::{Context, Result, anyhow, bail, ensure};
use aws_lc_rs::{
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
};
use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine as _};
use reqwest::Url;
use serde_json::Value;
use std::env;

pub(crate) const TEST_OAUTH_BASE_URL_ENV: &str = "XH_TEST_OAUTH_BASE_URL";

#[derive(Clone)]
pub(crate) struct PkcePair {
    pub verifier: String,
    pub challenge: String,
}

impl PkcePair {
    pub(crate) fn generate() -> Result<Self> {
        let verifier = random_base64url(32)?;
        let challenge = sha256_base64url(verifier.as_bytes());
        Ok(Self {
            verifier,
            challenge,
        })
    }
}

pub(crate) fn random_bytes(len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow!("cannot generate secure random bytes"))?;
    Ok(buf)
}

pub(crate) fn random_base64url(byte_len: usize) -> Result<String> {
    Ok(BASE64_URL_SAFE_NO_PAD.encode(random_bytes(byte_len)?))
}

pub(crate) fn random_hex(byte_len: usize) -> Result<String> {
    let bytes = random_bytes(byte_len)?;
    let mut out = String::with_capacity(bytes.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

pub(crate) fn sha256_base64url(input: &[u8]) -> String {
    let sum = digest(&SHA256, input);
    BASE64_URL_SAFE_NO_PAD.encode(sum.as_ref())
}

pub(crate) fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

pub(crate) fn form_encode(fields: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in fields.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(k));
        out.push('=');
        out.push_str(&percent_encode(v));
    }
    out
}

pub(crate) fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                ensure!(i + 2 < bytes.len(), "truncated percent-encoding");
                let hi = hex_nibble(bytes[i + 1]).context("invalid percent-encoding")?;
                let lo = hex_nibble(bytes[i + 2]).context("invalid percent-encoding")?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).context("percent-decoded value is not valid UTF-8")
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn parse_query_pairs(query: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if let (Ok(k), Ok(v)) = (percent_decode(k), percent_decode(v)) {
            out.push((k, v));
        }
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ParsedAuthInput {
    pub code: Option<String>,
    pub state: Option<String>,
    pub client_id: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// Parses manual OAuth input: full callback URL, `code#state`, `code=...&state=...`, or bare code.
pub(crate) fn parse_authorization_input(input: &str) -> ParsedAuthInput {
    let value = input.trim();
    if value.is_empty() {
        return ParsedAuthInput::default();
    }
    if let Ok(url) = Url::parse(value) {
        let mut parsed = ParsedAuthInput::default();
        for (k, v) in url.query_pairs() {
            if v.is_empty() {
                continue;
            }
            match k.as_ref() {
                "code" => parsed.code = Some(v.into_owned()),
                "state" => parsed.state = Some(v.into_owned()),
                "client_id" => parsed.client_id = Some(v.into_owned()),
                "error" => parsed.error = Some(v.into_owned()),
                "error_description" => parsed.error_description = Some(v.into_owned()),
                _ => {}
            }
        }
        return parsed;
    }
    if let Some((code, state)) = value.split_once('#') {
        return ParsedAuthInput {
            code: (!code.is_empty()).then(|| code.to_owned()),
            state: (!state.is_empty()).then(|| state.to_owned()),
            ..Default::default()
        };
    }
    if value.contains("code=") || value.contains("error=") {
        let mut parsed = ParsedAuthInput::default();
        for (k, v) in parse_query_pairs(value) {
            if v.is_empty() {
                continue;
            }
            match k.as_str() {
                "code" => parsed.code = Some(v),
                "state" => parsed.state = Some(v),
                "client_id" => parsed.client_id = Some(v),
                "error" => parsed.error = Some(v),
                "error_description" => parsed.error_description = Some(v),
                _ => {}
            }
        }
        return parsed;
    }
    ParsedAuthInput {
        code: Some(value.to_owned()),
        ..Default::default()
    }
}

pub(crate) fn decode_jwt_payload(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let trimmed = payload.trim_end_matches('=');
    let bytes = BASE64_URL_SAFE_NO_PAD.decode(trimmed.as_bytes()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn extract_openai_account_id(token: &str) -> Option<String> {
    let payload = decode_jwt_payload(token)?;
    payload
        .get("https://api.openai.com/auth")?
        .get("chatgpt_account_id")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn extract_jwt_email(token: &str) -> Option<String> {
    let payload = decode_jwt_payload(token)?;
    payload
        .get("email")
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .get("https://api.openai.com/profile")
                .and_then(|p| p.get("email"))
                .and_then(Value::as_str)
        })
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn extract_jwt_sub(token: &str) -> Option<String> {
    let payload = decode_jwt_payload(token)?;
    payload
        .get("sub")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn is_loopback_http_url(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > 2048
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

pub(crate) fn test_oauth_base_url() -> Result<Option<String>> {
    let Ok(raw) = env::var(TEST_OAUTH_BASE_URL_ENV) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    ensure!(
        is_loopback_http_url(trimmed),
        "{TEST_OAUTH_BASE_URL_ENV} must be a loopback http://127.0.0.1:<port>, http://localhost:<port>, or http://[::1]:<port> URL"
    );
    Ok(Some(trimmed.trim_end_matches('/').to_owned()))
}

pub(crate) fn trusted_auth_url(raw: &str, allow_loopback_http: bool) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 4096
            && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace()),
        "untrusted OAuth URL"
    );
    let url = Url::parse(trimmed).context("invalid OAuth URL")?;
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.has_host(),
        "untrusted OAuth URL"
    );
    match url.scheme() {
        "https" => Ok(url.to_string()),
        "http"
            if allow_loopback_http
                && url.port().is_some()
                && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) =>
        {
            Ok(url.to_string())
        }
        _ => bail!("untrusted OAuth URL scheme (expected https)"),
    }
}

pub(crate) fn normalize_domain(input: &str) -> Result<Option<String>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    ensure!(
        trimmed.len() <= 256 && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace()),
        "invalid domain"
    );
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let url = Url::parse(&candidate).context("invalid domain")?;
    ensure!(
        matches!(url.scheme(), "https" | "http")
            && url.username().is_empty()
            && url.password().is_none(),
        "invalid domain"
    );
    let host = url
        .host_str()
        .context("invalid domain")?
        .to_ascii_lowercase();
    ensure!(
        !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')),
        "invalid domain"
    );
    Ok(Some(host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_generates_rfc7636_s256_pair() {
        let pair = PkcePair::generate().unwrap();
        assert_eq!(pair.verifier.len(), 43);
        assert_eq!(pair.challenge.len(), 43);
        assert_eq!(sha256_base64url(pair.verifier.as_bytes()), pair.challenge);
        // RFC 7636 Appendix B test vector
        assert_eq!(
            sha256_base64url(b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn parses_url_hash_query_and_bare_auth_inputs() {
        let from_url = parse_authorization_input(
            "http://localhost:1455/auth/callback?code=abc123&state=st99&client_id=cid-1",
        );
        assert_eq!(from_url.code.as_deref(), Some("abc123"));
        assert_eq!(from_url.state.as_deref(), Some("st99"));
        assert_eq!(from_url.client_id.as_deref(), Some("cid-1"));

        let from_hash = parse_authorization_input("mycode#mystate");
        assert_eq!(from_hash.code.as_deref(), Some("mycode"));
        assert_eq!(from_hash.state.as_deref(), Some("mystate"));

        let from_query = parse_authorization_input("code=qcode&state=qstate");
        assert_eq!(from_query.code.as_deref(), Some("qcode"));
        assert_eq!(from_query.state.as_deref(), Some("qstate"));

        let bare = parse_authorization_input("  bare-code  ");
        assert_eq!(bare.code.as_deref(), Some("bare-code"));
        assert_eq!(bare.state, None);
    }

    #[test]
    fn loopback_and_trusted_url_validation() {
        assert!(is_loopback_http_url("http://127.0.0.1:8080"));
        assert!(is_loopback_http_url("http://localhost:9999"));
        assert!(is_loopback_http_url("http://[::1]:1234"));
        assert!(!is_loopback_http_url("http://example.com:8080"));
        assert!(!is_loopback_http_url("http://127.0.0.1"));
        assert!(!is_loopback_http_url("https://127.0.0.1:8080"));
        assert!(!is_loopback_http_url("http://127.0.0.1:8080?x=1"));

        assert!(trusted_auth_url("https://auth.openai.com/codex/device", false).is_ok());
        assert!(trusted_auth_url("http://127.0.0.1:8080/auth", false).is_err());
        assert!(trusted_auth_url("http://127.0.0.1:8080/auth", true).is_ok());
        assert!(trusted_auth_url("http://evil.example:8080/auth", true).is_err());
        assert!(trusted_auth_url("file:///etc/passwd", true).is_err());
    }

    #[test]
    fn extracts_openai_account_id_and_email_from_jwt() {
        let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
        let payload = BASE64_URL_SAFE_NO_PAD.encode(
            r#"{"email":"alice@example.com","https://api.openai.com/auth":{"chatgpt_account_id":"acct_42"}}"#,
        );
        let jwt = format!("{header}.{payload}.sig");
        assert_eq!(extract_openai_account_id(&jwt).as_deref(), Some("acct_42"));
        assert_eq!(
            extract_jwt_email(&jwt).as_deref(),
            Some("alice@example.com")
        );
    }
}
