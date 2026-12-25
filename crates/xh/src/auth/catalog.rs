//! Canonical 10-provider OAuth catalog, alias resolution, and endpoint mapping.
use crate::auth::{
    pkce::{normalize_domain, test_oauth_base_url},
    store::StoredCredential,
};
use anyhow::{Context, Result};
use std::env;
use xh_protocol::auth::{AuthMethodInfo, AuthProviderInfo};

// Priority 1: `pi` built-in OAuth client IDs and endpoints.
pub(crate) const ANTHROPIC_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub(crate) const ANTHROPIC_SCOPES: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
pub(crate) const ANTHROPIC_COPY_CODE_REDIRECT_URI: &str =
    "https://platform.claude.com/oauth/code/callback";
pub(crate) const ANTHROPIC_CALLBACK_PORT: u16 = 53692;

pub(crate) const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub(crate) const CODEX_SCOPE: &str = "openid profile email offline_access";
pub(crate) const CODEX_CALLBACK_PORT: u16 = 1455;
pub(crate) const CODEX_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
pub(crate) const CODEX_DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";

pub(crate) const OPENAI_DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub(crate) const OPENAI_RESOURCE: &str = "https://api.openai.com/v1";
pub(crate) const OPENAI_DIRECT_SCOPE: &str = "chatgpt.tokens.use.direct";
pub(crate) const OPENAI_SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub(crate) const OPENAI_CALLBACK_PORT: u16 = 1455;
pub(crate) const OPENAI_REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";

pub(crate) const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
pub(crate) const COPILOT_API_VERSION: &str = "2026-06-01";
pub(crate) const COPILOT_USER_AGENT: &str = "GitHubCopilotChat/0.35.0";
pub(crate) const COPILOT_EDITOR_VERSION: &str = "vscode/1.107.0";
pub(crate) const COPILOT_PLUGIN_VERSION: &str = "copilot-chat/0.35.0";
pub(crate) const COPILOT_INTEGRATION_ID: &str = "vscode-chat";

pub(crate) const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
pub(crate) const KIMI_DEFAULT_OAUTH_HOST: &str = "https://auth.kimi.com";

pub(crate) const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
pub(crate) const XAI_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";

pub(crate) const META_CLIENT_ID: &str = "1031625952748946";

pub(crate) const GOOGLE_DEFAULT_CLIENT_ID: &str =
    "1023131902207-qip7ip8p3hl0hi4cptjkv2dkigkt03om.apps.googleusercontent.com";
pub(crate) const GOOGLE_DEFAULT_CLIENT_SECRET: &str = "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";
pub(crate) const GOOGLE_QUOTA_SCOPE: &str =
    "https://www.googleapis.com/auth/generative-language.peruserquota";
pub(crate) const GOOGLE_SCOPES: &str =
    "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota";

// Priority 2 (`fx` fallback where `pi` has no built-in OAuth credentials).
pub(crate) const VERCEL_CLIENT_ID: &str = "cl_zzh5hiOZbwJ9bfqEcYqPIJv3TaPaEYL0";
pub(crate) const VERCEL_DEFAULT_ISSUER: &str = "https://vercel.com";
pub(crate) const VERCEL_SCOPE: &str = "openid offline_access";

#[derive(Clone, Copy, Debug)]
pub(crate) struct MethodSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub kind: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ProviderSpec {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub name: &'static str,
    pub description: &'static str,
    pub is_subscription: bool,
    pub methods: &'static [MethodSpec],
}

pub(crate) const PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        id: "anthropic",
        aliases: &["claude"],
        name: "Anthropic (Claude Pro/Max)",
        description: "Claude Pro/Max subscription OAuth or Anthropic API key",
        is_subscription: true,
        methods: &[
            MethodSpec {
                id: "browser",
                label: "Claude Pro/Max (Browser)",
                description: "Sign in via browser with PKCE loopback callback or manual URL paste",
                kind: "browser_oauth",
            },
            MethodSpec {
                id: "copy_code",
                label: "Claude Pro/Max (Headless code)",
                description: "Open link on any device and paste the code#state value",
                kind: "copy_code_oauth",
            },
            MethodSpec {
                id: "api_key",
                label: "Anthropic API key",
                description: "Store an Anthropic API key (x-api-key)",
                kind: "api_key",
            },
        ],
    },
    ProviderSpec {
        id: "github-copilot",
        aliases: &["copilot"],
        name: "GitHub Copilot",
        description: "GitHub Copilot individual, business, or enterprise subscription",
        is_subscription: true,
        methods: &[
            MethodSpec {
                id: "device",
                label: "GitHub Copilot (github.com)",
                description: "Device code login on github.com",
                kind: "device_code",
            },
            MethodSpec {
                id: "enterprise",
                label: "GitHub Copilot (Enterprise)",
                description: "Device code login for a GitHub Enterprise domain",
                kind: "device_code",
            },
        ],
    },
    ProviderSpec {
        id: "google",
        aliases: &["gemini", "google-ai-ultra"],
        name: "Google (AI Plan & Gemini)",
        description: "Google AI Pro/Ultra Plan OAuth or Gemini API key",
        is_subscription: true,
        methods: &[
            MethodSpec {
                id: "browser",
                label: "Google AI Pro/Ultra Plan (Browser)",
                description: "Sign in with Google Desktop OAuth (PKCE + DPoP)",
                kind: "browser_oauth",
            },
            MethodSpec {
                id: "api_key",
                label: "Gemini API key",
                description: "Store a Gemini Developer API key (x-goog-api-key)",
                kind: "api_key",
            },
        ],
    },
    ProviderSpec {
        id: "kimi-coding",
        aliases: &["kimi"],
        name: "Kimi Code (Subscription)",
        description: "Kimi Code subscription OAuth or API key",
        is_subscription: true,
        methods: &[
            MethodSpec {
                id: "device",
                label: "Sign in with Kimi Code",
                description: "Device authorization grant against auth.kimi.com",
                kind: "device_code",
            },
            MethodSpec {
                id: "api_key",
                label: "Kimi API key",
                description: "Store a Kimi Code API key",
                kind: "api_key",
            },
        ],
    },
    ProviderSpec {
        id: "meta",
        aliases: &["muse"],
        name: "Meta (Muse Subscription)",
        description: "Meta Muse Code OAuth subscription or Model API key",
        is_subscription: true,
        methods: &[
            MethodSpec {
                id: "device",
                label: "Sign in with Meta (Muse)",
                description: "OIDC device flow + daily Model API key minting",
                kind: "device_code",
            },
            MethodSpec {
                id: "api_key",
                label: "Meta Model API key",
                description: "Store a Meta Model API key",
                kind: "api_key",
            },
        ],
    },
    ProviderSpec {
        id: "openai",
        aliases: &["openai-api"],
        name: "OpenAI (ChatGPT Direct / API)",
        description: "OpenAI Responses API via Sign in with ChatGPT or API key",
        is_subscription: true,
        methods: &[
            MethodSpec {
                id: "browser",
                label: "Sign in with ChatGPT",
                description: "Dynamic client registration via browser callback",
                kind: "browser_oauth",
            },
            MethodSpec {
                id: "api_key",
                label: "OpenAI API key",
                description: "Store an OpenAI API key",
                kind: "api_key",
            },
        ],
    },
    ProviderSpec {
        id: "openai-codex",
        aliases: &["codex", "chatgpt"],
        name: "OpenAI Codex (ChatGPT Plus/Pro)",
        description: "ChatGPT Plus/Pro Codex subscription OAuth",
        is_subscription: true,
        methods: &[
            MethodSpec {
                id: "browser",
                label: "ChatGPT Plus/Pro (Browser)",
                description: "Sign in via browser with PKCE callback or redirect URL paste",
                kind: "browser_oauth",
            },
            MethodSpec {
                id: "device",
                label: "ChatGPT Plus/Pro (Device code)",
                description: "Sign in headlessly with a one-time device code",
                kind: "device_code",
            },
        ],
    },
    ProviderSpec {
        id: "openrouter",
        aliases: &[],
        name: "OpenRouter",
        description: "OpenRouter OAuth PKCE key exchange or API key",
        is_subscription: false,
        methods: &[
            MethodSpec {
                id: "browser",
                label: "Sign in with OpenRouter",
                description: "Browser PKCE exchange for a permanent OpenRouter API key",
                kind: "browser_oauth",
            },
            MethodSpec {
                id: "api_key",
                label: "OpenRouter API key",
                description: "Store an OpenRouter API key",
                kind: "api_key",
            },
        ],
    },
    ProviderSpec {
        id: "vercel-gateway",
        aliases: &["gateway", "vercel"],
        name: "Vercel AI Gateway",
        description: "Sign in with Vercel OIDC device flow or AI Gateway API key",
        is_subscription: false,
        methods: &[
            MethodSpec {
                id: "device",
                label: "Sign in with Vercel",
                description: "OIDC discovery + device flow against vercel.com",
                kind: "device_code",
            },
            MethodSpec {
                id: "api_key",
                label: "Vercel AI Gateway API key",
                description: "Store a Vercel AI Gateway API key",
                kind: "api_key",
            },
        ],
    },
    ProviderSpec {
        id: "xai",
        aliases: &["grok"],
        name: "xAI (SuperGrok / X Premium)",
        description: "SuperGrok / X Premium OAuth or xAI API key",
        is_subscription: true,
        methods: &[
            MethodSpec {
                id: "browser",
                label: "SuperGrok / X Premium (Browser)",
                description: "Browser PKCE authorization flow via auth.x.ai",
                kind: "browser_oauth",
            },
            MethodSpec {
                id: "device",
                label: "SuperGrok / X Premium (Device code)",
                description: "Device authorization flow via auth.x.ai",
                kind: "device_code",
            },
            MethodSpec {
                id: "api_key",
                label: "xAI API key",
                description: "Store an xAI API key",
                kind: "api_key",
            },
        ],
    },
];

pub(crate) fn resolve_provider(input: &str) -> Option<&'static ProviderSpec> {
    let needle = input.trim();
    PROVIDERS.iter().find(|spec| {
        spec.id.eq_ignore_ascii_case(needle)
            || spec
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(needle))
    })
}

pub(crate) fn google_client_id() -> String {
    env::var("XH_GOOGLE_OAUTH_CLIENT_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| GOOGLE_DEFAULT_CLIENT_ID.to_owned())
}

pub(crate) fn google_client_secret_for(client_id: &str) -> Option<String> {
    let custom_secret = env::var("XH_GOOGLE_OAUTH_CLIENT_SECRET")
        .ok()
        .or_else(|| env::var("FX_GOOGLE_OAUTH_CLIENT_SECRET").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if custom_secret.is_some() {
        return custom_secret;
    }
    if client_id == GOOGLE_DEFAULT_CLIENT_ID {
        Some(GOOGLE_DEFAULT_CLIENT_SECRET.to_owned())
    } else {
        None
    }
}

pub(crate) fn google_client_secret() -> Option<String> {
    let cid = google_client_id();
    google_client_secret_for(&cid)
}

pub(crate) fn method_infos(spec: &ProviderSpec) -> Vec<AuthMethodInfo> {
    spec.methods
        .iter()
        .map(|m| {
            let (available, unavailable_reason) =
                if spec.id == "google" && m.id == "browser" && google_client_secret().is_none() {
                    (
                        false,
                        Some(
                            "Set XH_GOOGLE_OAUTH_CLIENT_SECRET for custom XH_GOOGLE_OAUTH_CLIENT_ID"
                                .to_owned(),
                        ),
                    )
                } else {
                    (true, None)
                };
            AuthMethodInfo {
                id: m.id.to_owned(),
                label: m.label.to_owned(),
                description: m.description.to_owned(),
                kind: m.kind.to_owned(),
                available,
                unavailable_reason,
            }
        })
        .collect()
}

pub(crate) fn provider_info(
    spec: &ProviderSpec,
    stored: Option<&StoredCredential>,
    configured_in_models_json: bool,
) -> AuthProviderInfo {
    AuthProviderInfo {
        id: spec.id.to_owned(),
        aliases: spec.aliases.iter().map(|s| (*s).to_owned()).collect(),
        name: spec.name.to_owned(),
        description: spec.description.to_owned(),
        is_subscription: spec.is_subscription,
        signed_in: stored.is_some(),
        credential_kind: stored.map(|c| c.credential_kind().to_owned()),
        account: stored.and_then(StoredCredential::account_hint),
        configured_in_models_json,
        methods: method_infos(spec),
    }
}

/// Resolved OAuth endpoints honoring `XH_TEST_OAUTH_BASE_URL` when set.
pub(crate) struct OAuthEndpoints {
    pub test_base: Option<String>,
}

impl OAuthEndpoints {
    pub(crate) fn load() -> Result<Self> {
        Ok(Self {
            test_base: test_oauth_base_url()?,
        })
    }

    pub(crate) fn allow_loopback_http(&self) -> bool {
        self.test_base.is_some()
    }

    pub(crate) fn anthropic_authorize(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/anthropic/authorize"),
            None => "https://claude.ai/oauth/authorize".into(),
        }
    }

    pub(crate) fn anthropic_token(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/anthropic/token"),
            None => "https://platform.claude.com/v1/oauth/token".into(),
        }
    }

    pub(crate) fn codex_authorize(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openai-codex/authorize"),
            None => "https://auth.openai.com/oauth/authorize".into(),
        }
    }

    pub(crate) fn codex_token(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openai-codex/token"),
            None => "https://auth.openai.com/oauth/token".into(),
        }
    }

    pub(crate) fn codex_device_usercode(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openai-codex/device/usercode"),
            None => "https://auth.openai.com/api/accounts/deviceauth/usercode".into(),
        }
    }

    pub(crate) fn codex_device_token(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openai-codex/device/token"),
            None => "https://auth.openai.com/api/accounts/deviceauth/token".into(),
        }
    }

    pub(crate) fn codex_device_verification_uri(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openai-codex/device"),
            None => "https://auth.openai.com/codex/device".into(),
        }
    }

    pub(crate) fn codex_revoke(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openai-codex/revoke"),
            None => "https://auth.openai.com/oauth/revoke".into(),
        }
    }

    pub(crate) fn openai_authorize(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openai/authorize"),
            None => "https://auth.openai.com/api/accounts/authorize".into(),
        }
    }

    pub(crate) fn openai_token(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openai/token"),
            None => "https://auth.openai.com/api/accounts/oauth/token".into(),
        }
    }

    pub(crate) fn copilot_device_code(&self, domain: &str) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/github-copilot/device/code"),
            None => format!("https://{domain}/login/device/code"),
        }
    }

    pub(crate) fn copilot_access_token(&self, domain: &str) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/github-copilot/access_token"),
            None => format!("https://{domain}/login/oauth/access_token"),
        }
    }

    pub(crate) fn copilot_token(&self, domain: &str) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/github-copilot/copilot_token"),
            None => format!("https://api.{domain}/copilot_internal/v2/token"),
        }
    }

    pub(crate) fn copilot_models_base(&self, derived_base: &str) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/github-copilot"),
            None => derived_base.trim_end_matches('/').to_owned(),
        }
    }

    pub(crate) fn kimi_device_auth(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/kimi-coding/device_authorization"),
            None => {
                let host = env::var("KIMI_CODE_OAUTH_HOST")
                    .ok()
                    .or_else(|| env::var("KIMI_OAUTH_HOST").ok())
                    .map(|s| s.trim().trim_end_matches('/').to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| KIMI_DEFAULT_OAUTH_HOST.to_owned());
                format!("{host}/api/oauth/device_authorization")
            }
        }
    }

    pub(crate) fn kimi_token(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/kimi-coding/token"),
            None => {
                let host = env::var("KIMI_CODE_OAUTH_HOST")
                    .ok()
                    .or_else(|| env::var("KIMI_OAUTH_HOST").ok())
                    .map(|s| s.trim().trim_end_matches('/').to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| KIMI_DEFAULT_OAUTH_HOST.to_owned());
                format!("{host}/api/oauth/token")
            }
        }
    }

    pub(crate) fn xai_device_code(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/xai/device/code"),
            None => "https://auth.x.ai/oauth2/device/code".into(),
        }
    }

    pub(crate) fn xai_authorize(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/xai/authorize"),
            None => "https://auth.x.ai/oauth2/authorize".into(),
        }
    }

    pub(crate) fn xai_token(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/xai/token"),
            None => "https://auth.x.ai/oauth2/token".into(),
        }
    }

    pub(crate) fn xai_revoke(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/xai/revoke"),
            None => "https://auth.x.ai/oauth2/revoke".into(),
        }
    }

    pub(crate) fn openrouter_auth(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openrouter/auth"),
            None => "https://openrouter.ai/auth".into(),
        }
    }

    pub(crate) fn openrouter_keys(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/openrouter/keys"),
            None => "https://openrouter.ai/api/v1/auth/keys".into(),
        }
    }

    pub(crate) fn meta_device_auth(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/meta/device/authorization"),
            None => "https://auth.meta.com/oidc/device/authorization/".into(),
        }
    }

    pub(crate) fn meta_device_token(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/meta/device/token"),
            None => "https://auth.meta.com/oidc/device/token/".into(),
        }
    }

    pub(crate) fn meta_mint(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/meta/mint"),
            None => "https://api.meta.ai/muse-code/key".into(),
        }
    }

    pub(crate) fn vercel_issuer(&self, stored_issuer: Option<&str>) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/vercel-gateway"),
            None => stored_issuer
                .map(|s| s.trim_end_matches('/').to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| VERCEL_DEFAULT_ISSUER.to_owned()),
        }
    }

    pub(crate) fn google_authorize(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/google/auth"),
            None => "https://accounts.google.com/o/oauth2/v2/auth".into(),
        }
    }

    pub(crate) fn google_token(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/google/token"),
            None => "https://oauth2.googleapis.com/token".into(),
        }
    }

    pub(crate) fn google_revoke(&self) -> String {
        match &self.test_base {
            Some(base) => format!("{base}/google/revoke"),
            None => "https://oauth2.googleapis.com/revoke".into(),
        }
    }
}

/// Extract `proxy-ep=...` from a GitHub Copilot token and convert `proxy.` -> `https://api.`.
pub(crate) fn copilot_base_url_from_token(token: &str, enterprise_domain: Option<&str>) -> String {
    for part in token.split(';') {
        if let Some(proxy_host) = part.trim().strip_prefix("proxy-ep=") {
            let host = proxy_host.trim();
            if !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
            {
                let api_host = match host.strip_prefix("proxy.") {
                    Some(rest) => format!("api.{rest}"),
                    None => host.to_owned(),
                };
                return format!("https://{api_host}");
            }
        }
    }
    if let Some(domain) = enterprise_domain
        && let Ok(Some(normalized)) = normalize_domain(domain)
    {
        return format!("https://copilot-api.{normalized}");
    }
    "https://api.individual.githubcopilot.com".into()
}

pub(crate) fn parse_enterprise_domain(input: Option<&str>) -> Result<Option<String>> {
    match input {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                normalize_domain(trimmed).context("invalid GitHub Enterprise domain")
            }
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_ten_providers_and_aliases_in_alphabetical_order() {
        assert_eq!(PROVIDERS.len(), 10);
        let expected = [
            ("anthropic", "claude"),
            ("github-copilot", "copilot"),
            ("google", "gemini"),
            ("kimi-coding", "kimi"),
            ("meta", "muse"),
            ("openai", "openai-api"),
            ("openai-codex", "codex"),
            ("openrouter", "openrouter"),
            ("vercel-gateway", "vercel"),
            ("xai", "grok"),
        ];
        for ((id, alias), spec) in expected.iter().zip(PROVIDERS.iter()) {
            assert_eq!(spec.id, *id);
            assert_eq!(resolve_provider(alias).unwrap().id, *id);
            assert_eq!(resolve_provider(id).unwrap().id, *id);
        }
        for pair in PROVIDERS.windows(2) {
            assert!(
                pair[0].id.to_ascii_lowercase() < pair[1].id.to_ascii_lowercase(),
                "{} should precede {}",
                pair[0].id,
                pair[1].id
            );
            assert!(
                pair[0].name.to_ascii_lowercase() < pair[1].name.to_ascii_lowercase(),
                "{} should precede {}",
                pair[0].name,
                pair[1].name
            );
        }
        assert_eq!(resolve_provider("chatgpt").unwrap().id, "openai-codex");
        assert_eq!(resolve_provider("gateway").unwrap().id, "vercel-gateway");
        assert_eq!(resolve_provider("google-ai-ultra").unwrap().id, "google");
    }

    #[test]
    fn derives_copilot_base_url_from_proxy_ep_or_enterprise() {
        let token = "tid=abc;exp=1700000000;proxy-ep=proxy.enterprise.githubcopilot.com;sku=ent";
        assert_eq!(
            copilot_base_url_from_token(token, None),
            "https://api.enterprise.githubcopilot.com"
        );
        assert_eq!(
            copilot_base_url_from_token("tid=abc;exp=1", Some("company.ghe.com")),
            "https://copilot-api.company.ghe.com"
        );
        assert_eq!(
            copilot_base_url_from_token("tid=abc;exp=1", None),
            "https://api.individual.githubcopilot.com"
        );
    }
}
