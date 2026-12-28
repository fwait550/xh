//! Built-in subscription provider inference definitions, model catalogs, and header builders.
use crate::auth::{
    catalog::{
        COPILOT_EDITOR_VERSION, COPILOT_INTEGRATION_ID, COPILOT_PLUGIN_VERSION, COPILOT_USER_AGENT,
        copilot_base_url_from_token,
    },
    store::StoredCredential,
};
use anyhow::{Context, Result, ensure};
use reqwest::{
    Url,
    header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    sync::OnceLock,
};

pub(crate) const ANTHROPIC_OAUTH_BETA: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,fine-grained-tool-streaming-2025-05-14";
pub(crate) const ANTHROPIC_OAUTH_USER_AGENT: &str = "claude-cli/2.1.322";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuiltinProtocol {
    OpenAiCompletion,
    OpenAiResponses,
    AnthropicMessages,
    GoogleGemini,
    GoogleInteractions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BuiltinModelSpec {
    pub id: String,
    pub name: String,
    pub protocol: BuiltinProtocol,
    pub base_url: Option<String>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BuiltinProviderRuntime {
    pub provider_id: String,
    pub protocol: BuiltinProtocol,
    pub base_url: String,
    pub default_model: String,
    pub fetch_models: bool,
    pub codex_mode: bool,
    pub claude_code_oauth: bool,
    pub models: Vec<BuiltinModelSpec>,
}

struct StaticModel {
    id: &'static str,
    name: &'static str,
    protocol: BuiltinProtocol,
    context_window: u64,
    max_output_tokens: Option<u64>,
    efforts: &'static [&'static str],
    default_effort: Option<&'static str>,
}

impl StaticModel {
    fn to_spec(&self) -> BuiltinModelSpec {
        BuiltinModelSpec {
            id: self.id.to_owned(),
            name: self.name.to_owned(),
            protocol: self.protocol,
            base_url: None,
            context_window: Some(self.context_window),
            max_output_tokens: self.max_output_tokens,
            efforts: self.efforts.iter().map(|s| (*s).to_owned()).collect(),
            default_effort: self.default_effort.map(str::to_owned),
        }
    }
}

#[derive(Deserialize)]
struct PiProviderCatalog {
    protocol: String,
    base_url: String,
    default_model: String,
    models: Vec<PiModelEntry>,
}

#[derive(Deserialize)]
struct PiModelEntry {
    id: String,
    name: String,
    context_window: Option<u64>,
    max_output_tokens: Option<u64>,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
}

fn pi_catalog() -> &'static BTreeMap<String, PiProviderCatalog> {
    static CATALOG: OnceLock<BTreeMap<String, PiProviderCatalog>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        use std::io::Read;
        let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/pi_models.json.gz"));
        let mut catalog = Vec::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .read_to_end(&mut catalog)
            .expect("valid embedded model catalog");
        serde_json::from_slice(&catalog).expect("embedded pi_models.json must be valid JSON")
    })
}

fn parse_pi_protocol(raw: &str) -> Option<BuiltinProtocol> {
    match raw {
        "openai-completion" => Some(BuiltinProtocol::OpenAiCompletion),
        "openai-responses" => Some(BuiltinProtocol::OpenAiResponses),
        "anthropic-messages" => Some(BuiltinProtocol::AnthropicMessages),
        "google-gemini" => Some(BuiltinProtocol::GoogleGemini),
        _ => None,
    }
}

pub(crate) fn is_adaptive_anthropic_model(id: &str) -> bool {
    let bare = id.rsplit('/').next().unwrap_or(id);
    if !bare.starts_with("claude-") {
        return false;
    }
    if bare.starts_with("claude-fable-") {
        return true;
    }
    if bare.contains("-4-5") || bare.contains("-4.5") {
        return false;
    }
    bare.contains("-4-6")
        || bare.contains("-4.6")
        || bare.contains("-4-7")
        || bare.contains("-4.7")
        || bare.contains("-4-8")
        || bare.contains("-4.8")
        || bare.contains("-5")
}

fn pi_model_efforts(id: &str, protocol: BuiltinProtocol, reasoning: bool) -> Vec<String> {
    if !reasoning {
        return vec![];
    }
    match protocol {
        BuiltinProtocol::OpenAiCompletion | BuiltinProtocol::OpenAiResponses => {
            EFFORTS_LMH.iter().map(|s| (*s).to_owned()).collect()
        }
        BuiltinProtocol::AnthropicMessages => {
            if is_adaptive_anthropic_model(id) {
                ["low", "medium", "high", "max"]
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect()
            } else {
                vec![]
            }
        }
        BuiltinProtocol::GoogleGemini => {
            if id.starts_with("gemini-3") || id.starts_with("gemini-4") {
                EFFORTS_LMH.iter().map(|s| (*s).to_owned()).collect()
            } else {
                vec![]
            }
        }
        BuiltinProtocol::GoogleInteractions => vec![],
    }
}

pub(crate) fn normalize_azure_endpoint(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 2048
            && !trimmed
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control()),
        "Azure OpenAI endpoint or resource name must be non-empty without whitespace"
    );
    if trimmed.contains("://") {
        let mut url = Url::parse(trimmed).context("invalid Azure OpenAI base URL")?;
        ensure!(
            url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "Azure OpenAI base URL must not contain credentials, a query, or a fragment"
        );
        let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && local),
            "use HTTPS for Azure OpenAI endpoints outside localhost"
        );
        let is_azure_host = url.host_str().is_some_and(|host| {
            let lower = host.to_ascii_lowercase();
            lower.ends_with(".openai.azure.com")
                || lower.ends_with(".cognitiveservices.azure.com")
                || lower.ends_with(".ai.azure.com")
        });
        if is_azure_host {
            let path = url.path().trim_end_matches('/');
            if path.is_empty() || path == "/openai" {
                url.set_path("/openai/v1");
            }
        }
        Ok(url.as_str().trim_end_matches('/').to_owned())
    } else {
        ensure!(
            trimmed.len() <= 128
                && !trimmed.starts_with('-')
                && !trimmed.ends_with('-')
                && trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "Azure OpenAI resource name must contain only ASCII letters, digits, and hyphens"
        );
        Ok(format!("https://{trimmed}.openai.azure.com/openai/v1"))
    }
}

pub(crate) fn validate_cloudflare_id(raw: &str, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 128
            && !matches!(trimmed, "." | "..")
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
        "{label} must contain only ASCII letters, digits, '.', '_', or '-'"
    );
    Ok(trimmed.to_owned())
}

fn resolve_cred_or_env(cred: &StoredCredential, name: &str) -> Option<String> {
    cred.env_value(name).map(str::to_owned).or_else(|| {
        env::var(name)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    })
}

const EFFORTS_LMH: &[&str] = &["low", "medium", "high"];
const EFFORTS_LMHX: &[&str] = &["low", "medium", "high", "xhigh"];
const EFFORTS_LMHXM: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const EFFORTS_MLMH: &[&str] = &["minimal", "low", "medium", "high"];
const EFFORTS_MLMHX: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];
const EFFORTS_MLMHXM: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];
const EFFORTS_NONE: &[&str] = &[];

const ANTHROPIC_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "claude-sonnet-5-5",
        name: "Claude Sonnet 5.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-opus-5-5",
        name: "Claude Opus 5.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-sonnet-5",
        name: "Claude Sonnet 5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-opus-5",
        name: "Claude Opus 5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-opus-4-8",
        name: "Claude Opus 4.8",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-opus-4-7",
        name: "Claude Opus 4.7",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-opus-4-6",
        name: "Claude Opus 4.6",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-sonnet-4-6",
        name: "Claude Sonnet 4.6",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-haiku-5-5",
        name: "Claude Haiku 5.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "claude-haiku-4-5",
        name: "Claude Haiku 4.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 200_000,
        max_output_tokens: Some(64_000),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
    StaticModel {
        id: "claude-opus-4-5",
        name: "Claude Opus 4.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 200_000,
        max_output_tokens: Some(64_000),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
    StaticModel {
        id: "claude-fable-5-2",
        name: "Claude Fable 5.2",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-fable-5-1",
        name: "Claude Fable 5.1",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-fable-5",
        name: "Claude Fable 5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
];

// All 11 models from `pi`'s `openai-codex.json`. Codex backend rejects `max_output_tokens`.
const OPENAI_CODEX_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "gpt-6.3-astra",
        name: "GPT-6.3 Astra",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6.2-astra",
        name: "GPT-6.2 Astra",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6.2-sol",
        name: "GPT-6.2 Sol",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 500_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6.1-sol",
        name: "GPT-6.1 Sol",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 500_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6.1-terra",
        name: "GPT-6.1 Terra",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 500_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-6-astra",
        name: "GPT-6 Astra",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6-sol",
        name: "GPT-6 Sol",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6-luna",
        name: "GPT-6 Luna",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-5.6-sol",
        name: "GPT-5.6 Sol",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-5.6-terra",
        name: "GPT-5.6 Terra",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-5.6-luna",
        name: "GPT-5.6 Luna",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: None,
        efforts: EFFORTS_LMHX,
        default_effort: Some("medium"),
    },
];

const OPENAI_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "gpt-5.4",
        name: "GPT-5.4",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-5.4-mini",
        name: "GPT-5.4 mini",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 400_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-5.4-nano",
        name: "GPT-5.4 nano",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 400_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("low"),
    },
    StaticModel {
        id: "gpt-5.4-pro",
        name: "GPT-5.4 Pro",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: Some(128_000),
        efforts: &["medium", "high", "xhigh"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6.3-astra",
        name: "GPT-6.3 Astra",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6.2-sol",
        name: "GPT-6.2 Sol",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6-luna",
        name: "GPT-6 Luna",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-5.5",
        name: "GPT-5.5",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 272_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-5.3-codex",
        name: "GPT-5.3 Codex",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 400_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-5.2",
        name: "GPT-5.2",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 400_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-5.1",
        name: "GPT-5.1",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 400_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMH,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-5",
        name: "GPT-5",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 400_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_MLMH,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-5-mini",
        name: "GPT-5 Mini",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 400_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_MLMH,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-5-nano",
        name: "GPT-5 Nano",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 400_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_MLMH,
        default_effort: Some("low"),
    },
    StaticModel {
        id: "gpt-4.1",
        name: "GPT-4.1",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_047_576,
        max_output_tokens: Some(32_768),
        efforts: EFFORTS_NONE,
        default_effort: None,
    },
    StaticModel {
        id: "gpt-4.1-mini",
        name: "GPT-4.1 mini",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_047_576,
        max_output_tokens: Some(32_768),
        efforts: EFFORTS_NONE,
        default_effort: None,
    },
    StaticModel {
        id: "gpt-4o",
        name: "GPT-4o",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 128_000,
        max_output_tokens: Some(16_384),
        efforts: EFFORTS_NONE,
        default_effort: None,
    },
    StaticModel {
        id: "o3",
        name: "o3",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 200_000,
        max_output_tokens: Some(100_000),
        efforts: EFFORTS_LMH,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "o4-mini",
        name: "o4-mini",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 200_000,
        max_output_tokens: Some(100_000),
        efforts: EFFORTS_LMH,
        default_effort: Some("medium"),
    },
];

// GitHub Copilot models from `pi`'s `github-copilot.json` with per-model protocol.
const GITHUB_COPILOT_MODELS: &[StaticModel] = &[
    // Anthropic Messages on `{base_url}/v1/messages`
    StaticModel {
        id: "claude-sonnet-5.5",
        name: "Claude Sonnet 5.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-opus-5.5",
        name: "Claude Opus 5.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-sonnet-5",
        name: "Claude Sonnet 5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-opus-4.8",
        name: "Claude Opus 4.8",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(64_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-sonnet-4.6",
        name: "Claude Sonnet 4.6",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(32_000),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-haiku-5.5",
        name: "Claude Haiku 5.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "claude-haiku-4.5",
        name: "Claude Haiku 4.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 200_000,
        max_output_tokens: Some(64_000),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
    StaticModel {
        id: "claude-fable-5.2",
        name: "Claude Fable 5.2",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "claude-fable-5.1",
        name: "Claude Fable 5.1",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    // OpenAI Responses
    StaticModel {
        id: "gpt-6.2-astra",
        name: "GPT-6.2 Astra",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6.2-sol",
        name: "GPT-6.2 Sol",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6.1-sol",
        name: "GPT-6.1 Sol",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6.1-terra",
        name: "GPT-6.1 Terra",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-6-astra",
        name: "GPT-6 Astra",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6-sol",
        name: "GPT-6 Sol",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-6-luna",
        name: "GPT-6 Luna",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-5.6-sol",
        name: "GPT-5.6 Sol",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-5.6-luna",
        name: "GPT-5.6 Luna",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gpt-5.3-codex",
        name: "GPT-5.3 Codex",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gpt-5.4-nano",
        name: "GPT-5.4 nano",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 400_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("low"),
    },
    StaticModel {
        id: "grok-4.7",
        name: "Grok 4.7",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 500_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "grok-4.5",
        name: "Grok 4.5",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 500_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMH,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "mai-code-2",
        name: "MAI Code 2",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "mai-code-2-flash",
        name: "MAI Code 2 Flash",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "mai-code-1.1-flash",
        name: "MAI-Code-1.1-Flash",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 256_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMH,
        default_effort: Some("medium"),
    },
    // OpenAI Completions (Gemini via Copilot)
    StaticModel {
        id: "gemini-4-neon",
        name: "Gemini 4 Neon",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gemini-4-hydrogen",
        name: "Gemini 4 Hydrogen",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMHX,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gemini-4-carbon",
        name: "Gemini 4 Carbon",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMH,
        default_effort: Some("high"),
    },
];

// All 6 models from `pi`'s `kimi-coding.json`.
const KIMI_CODING_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "kimi-for-coding",
        name: "Kimi K2.8 Preview",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_048_576,
        max_output_tokens: Some(32_768),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "kimi-for-coding-highspeed",
        name: "Kimi For Coding HighSpeed",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 262_144,
        max_output_tokens: Some(32_768),
        efforts: EFFORTS_NONE,
        default_effort: None,
    },
    StaticModel {
        id: "k3.1-pro",
        name: "Kimi K3.1 Pro",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_048_576,
        max_output_tokens: Some(1_048_576),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "k3.1-pro-highspeed",
        name: "Kimi K3.1 Pro Highspeed",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_048_576,
        max_output_tokens: Some(1_048_576),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "k3",
        name: "Kimi K3",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_048_576,
        max_output_tokens: Some(1_048_576),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "k3-256k",
        name: "Kimi K3-256K",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 262_144,
        max_output_tokens: Some(262_144),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
];

// All 4 models from `pi`'s `xai.json`.
const XAI_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "grok-4.7",
        name: "Grok 4.7",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 500_000,
        max_output_tokens: Some(500_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "grok-4.6",
        name: "Grok 4.6",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 500_000,
        max_output_tokens: Some(500_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "grok-4.5",
        name: "Grok 4.5",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 500_000,
        max_output_tokens: Some(500_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "grok-4.3",
        name: "Grok 4.3",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_000_000,
        max_output_tokens: Some(30_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("medium"),
    },
];

// Curated top models from `pi`'s `openrouter.json` (`fetch_models: true` discovers the rest).
const OPENROUTER_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "anthropic/claude-sonnet-5.5",
        name: "Anthropic: Claude Sonnet 5.5",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "anthropic/claude-opus-5.5",
        name: "Anthropic: Claude Opus 5.5",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "anthropic/claude-sonnet-4.6",
        name: "Anthropic: Claude Sonnet 4.6",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "openai/gpt-5.4",
        name: "OpenAI: GPT-5.4",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 272_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "google/gemini-2.5-pro",
        name: "Google: Gemini 2.5 Pro",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMH,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "deepseek/deepseek-r1",
        name: "DeepSeek: DeepSeek R1",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 163_840,
        max_output_tokens: Some(32_768),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
    StaticModel {
        id: "x-ai/grok-4.7",
        name: "xAI: Grok 4.7",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 500_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "auto",
        name: "OpenRouter Auto",
        protocol: BuiltinProtocol::OpenAiCompletion,
        context_window: 2_000_000,
        max_output_tokens: Some(30_000),
        efforts: EFFORTS_NONE,
        default_effort: None,
    },
];

// All 8 models from `pi`'s `meta.json`.
const META_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "muse-spark-1.3",
        name: "Muse Spark 1.3",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_048_576,
        max_output_tokens: Some(131_072),
        efforts: EFFORTS_MLMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "muse-spark-1.3-contributor",
        name: "Muse Spark 1.3 Contributor",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_048_576,
        max_output_tokens: Some(131_072),
        efforts: EFFORTS_MLMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "muse-spark-1.2",
        name: "Muse Spark 1.2",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_048_576,
        max_output_tokens: Some(131_072),
        efforts: EFFORTS_MLMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "muse-spark-1.2-contributor",
        name: "Muse Spark 1.2 Contributor",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_048_576,
        max_output_tokens: Some(131_072),
        efforts: EFFORTS_MLMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "muse-spark-1.1",
        name: "Muse Spark 1.1",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_048_576,
        max_output_tokens: Some(131_072),
        efforts: EFFORTS_MLMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "muse-wonder-1.0",
        name: "Muse Wonder",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_048_576,
        max_output_tokens: Some(131_072),
        efforts: EFFORTS_MLMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "muse-ember-1.1",
        name: "Muse Ember 1.1",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_048_576,
        max_output_tokens: Some(524_288),
        efforts: EFFORTS_MLMHXM,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "muse-ember-1.0",
        name: "Muse Ember",
        protocol: BuiltinProtocol::OpenAiResponses,
        context_window: 1_048_576,
        max_output_tokens: Some(524_288),
        efforts: EFFORTS_MLMHXM,
        default_effort: Some("medium"),
    },
];

// Curated top models from `pi`'s `vercel-ai-gateway.json` (`fetch_models: true`).
const VERCEL_GATEWAY_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "anthropic/claude-sonnet-5.5",
        name: "Claude Sonnet 5.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "anthropic/claude-opus-5.5",
        name: "Claude Opus 5.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "anthropic/claude-sonnet-4.6",
        name: "Claude Sonnet 4.6",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: &["low", "medium", "high", "max"],
        default_effort: Some("high"),
    },
    StaticModel {
        id: "anthropic/claude-haiku-5.5",
        name: "Claude Haiku 5.5",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(128_000),
        efforts: EFFORTS_LMHXM,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "google/gemini-2.5-pro",
        name: "Gemini 2.5 Pro",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_048_576,
        max_output_tokens: Some(65_535),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
    StaticModel {
        id: "google/gemini-2.5-flash",
        name: "Gemini 2.5 Flash",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(65_535),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
    StaticModel {
        id: "deepseek/deepseek-v4-pro",
        name: "DeepSeek V4 Pro",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_048_600,
        max_output_tokens: Some(1_048_600),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
    StaticModel {
        id: "alibaba/qwen4-max",
        name: "Qwen 4 Max",
        protocol: BuiltinProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: Some(384_000),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
];

// Models from `pi`'s `google.json` (Gemini Developer API key).
const GOOGLE_GEMINI_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "gemini-4-neon",
        name: "Gemini 4 Neon",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gemini-4-hydrogen",
        name: "Gemini 4 Hydrogen",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMHX,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gemini-4-carbon",
        name: "Gemini 4 Carbon",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(32_768),
        efforts: EFFORTS_LMH,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gemini-4-argon",
        name: "Gemini 4 Argon",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(32_768),
        efforts: EFFORTS_LMH,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gemini-3.8-flash",
        name: "Gemini 3.8 Flash",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMH,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gemini-3.5-flash",
        name: "Gemini 3.5 Flash",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_MLMH,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gemini-3.5-flash-lite",
        name: "Gemini 3.5 Flash Lite",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_MLMH,
        default_effort: Some("low"),
    },
    StaticModel {
        id: "gemini-3.1-pro-preview",
        name: "Gemini 3.1 Pro Preview",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMH,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gemini-3-flash-preview",
        name: "Gemini 3 Flash Preview",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_MLMH,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gemini-2.5-pro",
        name: "Gemini 2.5 Pro",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
    StaticModel {
        id: "gemini-2.5-flash",
        name: "Gemini 2.5 Flash",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMH,
        default_effort: None,
    },
    StaticModel {
        id: "gemini-2.5-flash-lite",
        name: "Gemini 2.5 Flash-Lite",
        protocol: BuiltinProtocol::GoogleGemini,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_NONE,
        default_effort: None,
    },
];

// All 4 models from `pi`'s `google-ai-ultra.json` (Google Interactions API).
const GOOGLE_INTERACTIONS_MODELS: &[StaticModel] = &[
    StaticModel {
        id: "gemini-4-neon",
        name: "Gemini 4 Neon",
        protocol: BuiltinProtocol::GoogleInteractions,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMHX,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gemini-4-hydrogen",
        name: "Gemini 4 Hydrogen",
        protocol: BuiltinProtocol::GoogleInteractions,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMHX,
        default_effort: Some("medium"),
    },
    StaticModel {
        id: "gemini-4-carbon",
        name: "Gemini 4 Carbon",
        protocol: BuiltinProtocol::GoogleInteractions,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_LMH,
        default_effort: Some("high"),
    },
    StaticModel {
        id: "gemini-3.5-flash-lite",
        name: "Gemini 3.5 Flash-Lite",
        protocol: BuiltinProtocol::GoogleInteractions,
        context_window: 1_048_576,
        max_output_tokens: Some(65_536),
        efforts: EFFORTS_MLMH,
        default_effort: Some("low"),
    },
];

pub(crate) fn is_copilot_catalog_model(model_id: &str) -> bool {
    GITHUB_COPILOT_MODELS.iter().any(|m| m.id == model_id)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CopilotModelCatalog {
    pub available_model_ids: Vec<String>,
    pub policy_model_ids: Vec<String>,
}

/// Parses GitHub Copilot `GET {base_url}/models` response matching `pi`'s rules.
pub(crate) fn parse_copilot_models_response(
    raw: &Value,
    allow_policy_fallback: bool,
) -> Result<CopilotModelCatalog> {
    let data = raw
        .get("data")
        .and_then(Value::as_array)
        .context("invalid Copilot /models response: missing data array")?;

    struct Item {
        id: String,
        picker_enabled: bool,
        policy_state: Option<String>,
    }

    let mut account_models = Vec::new();
    for entry in data {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let capabilities = obj.get("capabilities").and_then(Value::as_object);
        let supports = capabilities
            .and_then(|c| c.get("supports"))
            .and_then(Value::as_object);
        if supports
            .and_then(|s| s.get("tool_calls"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            continue;
        }
        if capabilities
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str)
            == Some("decisions")
        {
            continue;
        }
        let picker_enabled = obj
            .get("model_picker_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let policy_state = obj
            .get("policy")
            .and_then(Value::as_object)
            .and_then(|p| p.get("state"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        account_models.push(Item {
            id: id.to_owned(),
            picker_enabled,
            policy_state,
        });
    }

    let picker_ids: Vec<String> = account_models
        .iter()
        .filter(|m| m.picker_enabled && m.policy_state.as_deref() != Some("disabled"))
        .map(|m| m.id.clone())
        .collect();
    let use_policy_fallback = allow_policy_fallback && picker_ids.is_empty();
    let available_model_ids = if !picker_ids.is_empty() || !allow_policy_fallback {
        picker_ids
    } else {
        account_models
            .iter()
            .filter(|m| m.policy_state.as_deref() == Some("enabled"))
            .map(|m| m.id.clone())
            .collect()
    };
    let policy_model_ids = account_models
        .iter()
        .filter(|m| {
            m.policy_state.as_deref() == Some("unconfigured")
                && is_copilot_catalog_model(&m.id)
                && (m.picker_enabled || use_policy_fallback)
        })
        .map(|m| m.id.clone())
        .collect();

    Ok(CopilotModelCatalog {
        available_model_ids,
        policy_model_ids,
    })
}

pub(crate) fn builtin_runtime_for(
    provider_id: &str,
    cred: &StoredCredential,
    test_oauth_base: Option<&str>,
) -> Option<BuiltinProviderRuntime> {
    match provider_id {
        "anthropic" => Some(BuiltinProviderRuntime {
            provider_id: "anthropic".into(),
            protocol: BuiltinProtocol::AnthropicMessages,
            base_url: test_oauth_base
                .map(|b| format!("{b}/anthropic/v1"))
                .unwrap_or_else(|| "https://api.anthropic.com/v1".into()),
            default_model: "claude-sonnet-5-5".into(),
            fetch_models: false,
            codex_mode: false,
            claude_code_oauth: matches!(cred, StoredCredential::Oauth { .. }),
            models: ANTHROPIC_MODELS.iter().map(StaticModel::to_spec).collect(),
        }),
        "openai-codex" => Some(BuiltinProviderRuntime {
            provider_id: "openai-codex".into(),
            protocol: BuiltinProtocol::OpenAiResponses,
            base_url: test_oauth_base
                .map(|b| format!("{b}/openai-codex/v1"))
                .unwrap_or_else(|| "https://chatgpt.com/backend-api/codex".into()),
            default_model: "gpt-6.3-astra".into(),
            fetch_models: false,
            codex_mode: true,
            claude_code_oauth: false,
            models: OPENAI_CODEX_MODELS
                .iter()
                .map(StaticModel::to_spec)
                .collect(),
        }),
        "openai" => Some(BuiltinProviderRuntime {
            provider_id: "openai".into(),
            protocol: BuiltinProtocol::OpenAiResponses,
            base_url: test_oauth_base
                .map(|b| format!("{b}/openai/v1"))
                .unwrap_or_else(|| "https://api.openai.com/v1".into()),
            default_model: "gpt-5.4".into(),
            fetch_models: false,
            codex_mode: false,
            claude_code_oauth: false,
            models: OPENAI_MODELS.iter().map(StaticModel::to_spec).collect(),
        }),
        "github-copilot" => {
            let (base_url, available_models) = match cred {
                StoredCredential::Oauth {
                    access,
                    enterprise_domain,
                    base_url,
                    available_models,
                    ..
                } => (
                    base_url.clone().unwrap_or_else(|| {
                        copilot_base_url_from_token(access, enterprise_domain.as_deref())
                    }),
                    available_models.as_slice(),
                ),
                StoredCredential::ApiKey { .. } => {
                    ("https://api.individual.githubcopilot.com".into(), &[][..])
                }
            };
            let allowed: BTreeSet<&str> = available_models.iter().map(String::as_str).collect();
            let models: Vec<BuiltinModelSpec> = if allowed.is_empty() {
                GITHUB_COPILOT_MODELS
                    .iter()
                    .map(StaticModel::to_spec)
                    .collect()
            } else {
                let filtered: Vec<BuiltinModelSpec> = GITHUB_COPILOT_MODELS
                    .iter()
                    .filter(|m| allowed.contains(m.id))
                    .map(StaticModel::to_spec)
                    .collect();
                if filtered.is_empty() {
                    // Keep catalog models as fallback if account only advertised non-catalog IDs.
                    GITHUB_COPILOT_MODELS
                        .iter()
                        .map(StaticModel::to_spec)
                        .collect()
                } else {
                    filtered
                }
            };
            let default_model = models
                .first()
                .map(|m| m.id.clone())
                .unwrap_or_else(|| "claude-sonnet-5.5".into());
            let default_protocol = models
                .first()
                .map(|m| m.protocol)
                .unwrap_or(BuiltinProtocol::AnthropicMessages);
            Some(BuiltinProviderRuntime {
                provider_id: "github-copilot".into(),
                protocol: default_protocol,
                base_url: test_oauth_base
                    .map(|b| format!("{b}/github-copilot"))
                    .unwrap_or(base_url),
                default_model,
                fetch_models: false,
                codex_mode: false,
                claude_code_oauth: false,
                models,
            })
        }
        "kimi-coding" => Some(BuiltinProviderRuntime {
            provider_id: "kimi-coding".into(),
            protocol: BuiltinProtocol::OpenAiCompletion,
            base_url: test_oauth_base
                .map(|b| format!("{b}/kimi-coding/v1"))
                .unwrap_or_else(|| "https://api.kimi.com/coding/v1".into()),
            default_model: "kimi-for-coding".into(),
            fetch_models: false,
            codex_mode: false,
            claude_code_oauth: false,
            models: KIMI_CODING_MODELS
                .iter()
                .map(StaticModel::to_spec)
                .collect(),
        }),
        "xai" => Some(BuiltinProviderRuntime {
            provider_id: "xai".into(),
            protocol: BuiltinProtocol::OpenAiResponses,
            base_url: test_oauth_base
                .map(|b| format!("{b}/xai/v1"))
                .unwrap_or_else(|| "https://api.x.ai/v1".into()),
            default_model: "grok-4.7".into(),
            fetch_models: false,
            codex_mode: false,
            claude_code_oauth: false,
            models: XAI_MODELS.iter().map(StaticModel::to_spec).collect(),
        }),
        "openrouter" => Some(BuiltinProviderRuntime {
            provider_id: "openrouter".into(),
            protocol: BuiltinProtocol::OpenAiCompletion,
            base_url: test_oauth_base
                .map(|b| format!("{b}/openrouter/v1"))
                .unwrap_or_else(|| "https://openrouter.ai/api/v1".into()),
            default_model: "anthropic/claude-sonnet-5.5".into(),
            fetch_models: true,
            codex_mode: false,
            claude_code_oauth: false,
            models: OPENROUTER_MODELS.iter().map(StaticModel::to_spec).collect(),
        }),
        "meta" => Some(BuiltinProviderRuntime {
            provider_id: "meta".into(),
            protocol: BuiltinProtocol::OpenAiResponses,
            base_url: test_oauth_base
                .map(|b| format!("{b}/meta/v1"))
                .unwrap_or_else(|| "https://api.meta.ai/v1".into()),
            default_model: "muse-spark-1.3".into(),
            fetch_models: false,
            codex_mode: false,
            claude_code_oauth: false,
            models: META_MODELS.iter().map(StaticModel::to_spec).collect(),
        }),
        "vercel-gateway" => Some(BuiltinProviderRuntime {
            provider_id: "vercel-gateway".into(),
            protocol: BuiltinProtocol::AnthropicMessages,
            base_url: test_oauth_base
                .map(|b| format!("{b}/vercel-gateway/v1"))
                .unwrap_or_else(|| "https://ai-gateway.vercel.sh/v1".into()),
            default_model: "anthropic/claude-sonnet-5.5".into(),
            fetch_models: true,
            codex_mode: false,
            claude_code_oauth: false,
            models: VERCEL_GATEWAY_MODELS
                .iter()
                .map(StaticModel::to_spec)
                .collect(),
        }),
        "google" => match cred {
            StoredCredential::Oauth { .. } => Some(BuiltinProviderRuntime {
                provider_id: "google".into(),
                protocol: BuiltinProtocol::GoogleInteractions,
                base_url: test_oauth_base
                    .map(|b| format!("{b}/google/v1beta"))
                    .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta".into()),
                default_model: "gemini-4-neon".into(),
                fetch_models: false,
                codex_mode: false,
                claude_code_oauth: false,
                models: GOOGLE_INTERACTIONS_MODELS
                    .iter()
                    .map(StaticModel::to_spec)
                    .collect(),
            }),
            StoredCredential::ApiKey { .. } => {
                let mut models: Vec<BuiltinModelSpec> = GOOGLE_GEMINI_MODELS
                    .iter()
                    .map(StaticModel::to_spec)
                    .collect();
                let mut seen: BTreeSet<String> = models.iter().map(|m| m.id.clone()).collect();
                if let Some(catalog) = pi_catalog().get("google") {
                    for entry in &catalog.models {
                        if seen.insert(entry.id.clone()) {
                            models.push(BuiltinModelSpec {
                                id: entry.id.clone(),
                                name: entry.name.clone(),
                                protocol: BuiltinProtocol::GoogleGemini,
                                base_url: None,
                                context_window: entry.context_window,
                                max_output_tokens: entry.max_output_tokens,
                                efforts: pi_model_efforts(
                                    &entry.id,
                                    BuiltinProtocol::GoogleGemini,
                                    entry.reasoning,
                                ),
                                default_effort: None,
                            });
                        }
                    }
                }
                Some(BuiltinProviderRuntime {
                    provider_id: "google".into(),
                    protocol: BuiltinProtocol::GoogleGemini,
                    base_url: test_oauth_base
                        .map(|b| format!("{b}/google/v1beta"))
                        .unwrap_or_else(|| {
                            "https://generativelanguage.googleapis.com/v1beta".into()
                        }),
                    default_model: "gemini-4-neon".into(),
                    fetch_models: false,
                    codex_mode: false,
                    claude_code_oauth: false,
                    models,
                })
            }
        },
        other => pi_runtime_for(other, cred, test_oauth_base),
    }
}

fn pi_runtime_for(
    provider_id: &str,
    cred: &StoredCredential,
    test_oauth_base: Option<&str>,
) -> Option<BuiltinProviderRuntime> {
    let catalog = pi_catalog().get(provider_id)?;
    let default_protocol = parse_pi_protocol(&catalog.protocol)?;
    let (base_url, cf_account, cf_gateway) = if let Some(test_base) = test_oauth_base {
        let suffix = if provider_id == "google-vertex" {
            "v1beta"
        } else {
            "v1"
        };
        (format!("{test_base}/{provider_id}/{suffix}"), None, None)
    } else if provider_id == "azure" {
        let raw = resolve_cred_or_env(cred, "AZURE_OPENAI_BASE_URL")
            .or_else(|| resolve_cred_or_env(cred, "AZURE_OPENAI_RESOURCE_NAME"))?;
        let normalized = normalize_azure_endpoint(&raw).ok()?;
        (normalized, None, None)
    } else if provider_id == "cloudflare-workers-ai" {
        let acct = resolve_cred_or_env(cred, "CLOUDFLARE_ACCOUNT_ID")?;
        let acct = validate_cloudflare_id(&acct, "CLOUDFLARE_ACCOUNT_ID").ok()?;
        let resolved = catalog.base_url.replace("{CLOUDFLARE_ACCOUNT_ID}", &acct);
        (resolved, Some(acct), None)
    } else if provider_id == "cloudflare-ai-gateway" {
        let acct = resolve_cred_or_env(cred, "CLOUDFLARE_ACCOUNT_ID")?;
        let acct = validate_cloudflare_id(&acct, "CLOUDFLARE_ACCOUNT_ID").ok()?;
        let gw = resolve_cred_or_env(cred, "CLOUDFLARE_GATEWAY_ID")?;
        let gw = validate_cloudflare_id(&gw, "CLOUDFLARE_GATEWAY_ID").ok()?;
        let resolved = catalog
            .base_url
            .replace("{CLOUDFLARE_ACCOUNT_ID}", &acct)
            .replace("{CLOUDFLARE_GATEWAY_ID}", &gw);
        (resolved, Some(acct), Some(gw))
    } else {
        (catalog.base_url.clone(), None, None)
    };

    let models = catalog
        .models
        .iter()
        .map(|entry| {
            let model_protocol = entry
                .protocol
                .as_deref()
                .and_then(parse_pi_protocol)
                .unwrap_or(default_protocol);
            let model_base = if test_oauth_base.is_some() {
                None
            } else {
                entry.base_url.as_ref().map(|raw| {
                    let mut url = raw.clone();
                    if let Some(acct) = cf_account.as_deref() {
                        url = url.replace("{CLOUDFLARE_ACCOUNT_ID}", acct);
                    }
                    if let Some(gw) = cf_gateway.as_deref() {
                        url = url.replace("{CLOUDFLARE_GATEWAY_ID}", gw);
                    }
                    url
                })
            };
            BuiltinModelSpec {
                id: entry.id.clone(),
                name: entry.name.clone(),
                protocol: model_protocol,
                base_url: model_base,
                context_window: entry.context_window,
                max_output_tokens: entry.max_output_tokens,
                efforts: pi_model_efforts(&entry.id, model_protocol, entry.reasoning),
                default_effort: None,
            }
        })
        .collect();

    Some(BuiltinProviderRuntime {
        provider_id: provider_id.to_owned(),
        protocol: default_protocol,
        base_url,
        default_model: catalog.default_model.clone(),
        fetch_models: false,
        codex_mode: false,
        claude_code_oauth: false,
        models,
    })
}

#[cfg(test)]
fn build_request_headers(
    provider_id: &str,
    cred: &StoredCredential,
    model_id: Option<&str>,
) -> Result<HeaderMap> {
    build_request_headers_for_protocol(provider_id, cred, model_id, None)
}

/// Builds per-request HTTP headers for a provider + credential, taking the
/// resolved model protocol into account (for multi-protocol and custom providers).
pub(crate) fn build_request_headers_for_protocol(
    provider_id: &str,
    cred: &StoredCredential,
    model_id: Option<&str>,
    protocol: Option<BuiltinProtocol>,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    match (provider_id, cred) {
        ("anthropic", StoredCredential::Oauth { access, .. }) => {
            insert_sensitive_bearer(&mut headers, access)?;
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            headers.insert(
                "anthropic-beta",
                HeaderValue::from_static(ANTHROPIC_OAUTH_BETA),
            );
            headers.insert(
                USER_AGENT,
                HeaderValue::from_static(ANTHROPIC_OAUTH_USER_AGENT),
            );
            headers.insert("x-app", HeaderValue::from_static("cli"));
        }
        ("anthropic", StoredCredential::ApiKey { key, .. }) => {
            insert_sensitive_header(&mut headers, "x-api-key", key)?;
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        }
        (
            "openai-codex",
            StoredCredential::Oauth {
                access, account_id, ..
            },
        ) => {
            insert_sensitive_bearer(&mut headers, access)?;
            if let Some(acct) = account_id.as_deref().filter(|s| !s.is_empty()) {
                headers.insert(
                    HeaderName::from_static("chatgpt-account-id"),
                    HeaderValue::from_str(acct).context("invalid chatgpt-account-id header")?,
                );
            }
            headers.insert("originator", HeaderValue::from_static("pi"));
            headers.insert(
                "openai-beta",
                HeaderValue::from_static("responses=experimental"),
            );
        }
        ("github-copilot", StoredCredential::Oauth { access, .. })
        | ("github-copilot", StoredCredential::ApiKey { key: access, .. }) => {
            insert_sensitive_bearer(&mut headers, access)?;
            headers.insert(USER_AGENT, HeaderValue::from_static(COPILOT_USER_AGENT));
            headers.insert(
                "editor-version",
                HeaderValue::from_static(COPILOT_EDITOR_VERSION),
            );
            headers.insert(
                "editor-plugin-version",
                HeaderValue::from_static(COPILOT_PLUGIN_VERSION),
            );
            headers.insert(
                "copilot-integration-id",
                HeaderValue::from_static(COPILOT_INTEGRATION_ID),
            );
            let is_claude = protocol == Some(BuiltinProtocol::AnthropicMessages)
                || model_id.is_some_and(|m| m.starts_with("claude-"));
            if is_claude {
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
        }
        ("vercel-gateway", StoredCredential::Oauth { access, .. })
        | ("vercel-gateway", StoredCredential::ApiKey { key: access, .. }) => {
            insert_sensitive_bearer(&mut headers, access)?;
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        }
        ("google", StoredCredential::ApiKey { key, .. }) => {
            insert_sensitive_header(&mut headers, "x-goog-api-key", key)?;
        }
        ("google", StoredCredential::Oauth { access, .. }) => {
            insert_sensitive_bearer(&mut headers, access)?;
        }
        ("azure", StoredCredential::ApiKey { key, .. }) => {
            insert_sensitive_header(&mut headers, "api-key", key)?;
        }
        ("cloudflare-ai-gateway", StoredCredential::ApiKey { key, .. }) => {
            insert_sensitive_named_bearer(&mut headers, "cf-aig-authorization", key)?;
            if protocol == Some(BuiltinProtocol::AnthropicMessages) {
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
        }
        ("openrouter", StoredCredential::Oauth { access, .. })
        | ("openrouter", StoredCredential::ApiKey { key: access, .. }) => {
            insert_sensitive_bearer(&mut headers, access)?;
            if protocol == Some(BuiltinProtocol::AnthropicMessages) {
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
        }
        (_, StoredCredential::Oauth { access, .. }) => {
            insert_sensitive_bearer(&mut headers, access)?;
        }
        (_, StoredCredential::ApiKey { key, .. }) => match protocol {
            Some(BuiltinProtocol::AnthropicMessages) => {
                insert_sensitive_header(&mut headers, "x-api-key", key)?;
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
            Some(BuiltinProtocol::GoogleGemini) => {
                insert_sensitive_header(&mut headers, "x-goog-api-key", key)?;
            }
            _ => {
                insert_sensitive_bearer(&mut headers, key)?;
            }
        },
    }
    Ok(headers)
}

fn insert_sensitive_bearer(headers: &mut HeaderMap, token: &str) -> Result<()> {
    insert_sensitive_named_bearer(headers, AUTHORIZATION.as_str(), token)
}

fn insert_sensitive_named_bearer(
    headers: &mut HeaderMap,
    name: &'static str,
    token: &str,
) -> Result<()> {
    ensure!(
        !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
        "invalid bearer credential"
    );
    let mut val =
        HeaderValue::from_str(&format!("Bearer {token}")).context("invalid bearer token")?;
    val.set_sensitive(true);
    headers.insert(HeaderName::from_static(name), val);
    Ok(())
}

fn insert_sensitive_header(headers: &mut HeaderMap, name: &'static str, value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()),
        "invalid credential header value"
    );
    let mut val = HeaderValue::from_str(value).context("invalid credential value")?;
    val.set_sensitive(true);
    headers.insert(HeaderName::from_static(name), val);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_distinct_headers_for_anthropic_oauth_vs_api_key_and_google_oauth_vs_api_key() {
        let oauth = StoredCredential::Oauth {
            access: "oauth-tok".into(),
            refresh: "ref-tok".into(),
            expires: 9999999999999,
            account_id: Some("acct_1".into()),
            email: None,
            client_id: None,
            enterprise_domain: None,
            issuer: None,
            base_url: None,
            dpop_key: None,
            dpop_nonce: None,
            available_models: vec![],
        };
        let api_key = StoredCredential::ApiKey {
            key: "sk-key-1".into(),
            env: BTreeMap::new(),
        };

        let ant_oauth = build_request_headers("anthropic", &oauth, None).unwrap();
        assert_eq!(ant_oauth[AUTHORIZATION], "Bearer oauth-tok");
        assert!(ant_oauth.get("x-api-key").is_none());
        assert_eq!(ant_oauth["anthropic-beta"], ANTHROPIC_OAUTH_BETA);
        assert_eq!(ant_oauth["x-app"], "cli");

        let ant_key = build_request_headers("anthropic", &api_key, None).unwrap();
        assert_eq!(ant_key["x-api-key"], "sk-key-1");
        assert!(ant_key.get(AUTHORIZATION).is_none());

        let codex = build_request_headers("openai-codex", &oauth, None).unwrap();
        assert_eq!(codex["chatgpt-account-id"], "acct_1");
        assert_eq!(codex["originator"], "pi");
        assert_eq!(codex["openai-beta"], "responses=experimental");

        let g_oauth = builtin_runtime_for("google", &oauth, None).unwrap();
        assert_eq!(g_oauth.protocol, BuiltinProtocol::GoogleInteractions);
        assert_eq!(g_oauth.models.len(), 4);
        let g_oauth_hdrs = build_request_headers("google", &oauth, None).unwrap();
        assert_eq!(g_oauth_hdrs[AUTHORIZATION], "Bearer oauth-tok");

        let g_key = builtin_runtime_for("google", &api_key, None).unwrap();
        assert_eq!(g_key.protocol, BuiltinProtocol::GoogleGemini);
        let g_key_hdrs = build_request_headers("google", &api_key, None).unwrap();
        assert_eq!(g_key_hdrs["x-goog-api-key"], "sk-key-1");
    }

    #[test]
    fn filters_copilot_models_by_available_models() {
        let raw = json!({
            "data": [
                {"id": "claude-sonnet-5.5", "model_picker_enabled": true, "policy": {"state": "enabled"}},
                {"id": "grok-4.7", "model_picker_enabled": true, "policy": {"state": "unconfigured"}},
                {"id": "gpt-6.2-sol", "model_picker_enabled": true, "policy": {"state": "disabled"}},
                {"id": "no-tools", "model_picker_enabled": true, "capabilities": {"supports": {"tool_calls": false}}}
            ]
        });
        let parsed = parse_copilot_models_response(&raw, true).unwrap();
        assert_eq!(
            parsed.available_model_ids,
            vec!["claude-sonnet-5.5", "grok-4.7"]
        );
        assert_eq!(parsed.policy_model_ids, vec!["grok-4.7"]);

        let cred = StoredCredential::Oauth {
            access: "tid=1;proxy-ep=proxy.business.githubcopilot.com".into(),
            refresh: "gho_1".into(),
            expires: 9999999999999,
            account_id: None,
            email: None,
            client_id: None,
            enterprise_domain: None,
            issuer: None,
            base_url: None,
            dpop_key: None,
            dpop_nonce: None,
            available_models: vec!["claude-sonnet-5.5".into(), "gemini-4-neon".into()],
        };
        let rt = builtin_runtime_for("github-copilot", &cred, None).unwrap();
        assert_eq!(rt.base_url, "https://api.business.githubcopilot.com");
        let ids: Vec<&str> = rt.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["claude-sonnet-5.5", "gemini-4-neon"]);
        assert_eq!(rt.models[0].protocol, BuiltinProtocol::AnthropicMessages);
        assert_eq!(rt.models[1].protocol, BuiltinProtocol::OpenAiCompletion);
    }

    #[test]
    fn loads_all_pi_catalog_providers_with_expected_urls_protocols_and_efforts() {
        let plain_key = StoredCredential::ApiKey {
            key: "sk-test-123".into(),
            env: BTreeMap::new(),
        };
        assert_eq!(pi_catalog().len(), 31);

        // Google API key merges all 24 pi models while preserving gemini-4-neon default.
        let google_rt = builtin_runtime_for("google", &plain_key, None).unwrap();
        assert_eq!(google_rt.default_model, "gemini-4-neon");
        assert_eq!(google_rt.models.len(), 24);
        assert!(google_rt.models.iter().any(|m| m.id == "gemma-4-31b-it"));

        // Every provider works under test_oauth_base without touching real hosts.
        for pid in pi_catalog().keys() {
            let rt = builtin_runtime_for(pid, &plain_key, Some("http://127.0.0.1:9999")).unwrap();
            assert!(!rt.models.is_empty(), "{pid} should have models");
            assert!(
                rt.models.iter().any(|m| m.id == rt.default_model),
                "{pid} default_model {} missing from models",
                rt.default_model
            );
            assert!(
                rt.base_url.starts_with("http://127.0.0.1:9999/"),
                "{pid} base_url should use test_oauth_base: {}",
                rt.base_url
            );
            assert!(rt.models.iter().all(|m| m.base_url.is_none()));
        }

        // Anthropic-protocol providers end in /v1 so Protocol::Anthropic appends /messages.
        let minimax = builtin_runtime_for("minimax", &plain_key, None).unwrap();
        assert_eq!(minimax.base_url, "https://api.minimax.io/anthropic/v1");
        assert_eq!(minimax.protocol, BuiltinProtocol::AnthropicMessages);
        let minimax_cn = builtin_runtime_for("minimax-cn", &plain_key, None).unwrap();
        assert_eq!(minimax_cn.base_url, "https://api.minimaxi.com/anthropic/v1");

        let fireworks = builtin_runtime_for("fireworks", &plain_key, None).unwrap();
        assert_eq!(fireworks.base_url, "https://api.fireworks.ai/inference/v1");
        assert!(
            fireworks
                .models
                .iter()
                .any(|m| m.protocol == BuiltinProtocol::AnthropicMessages)
        );

        let opencode = builtin_runtime_for("opencode", &plain_key, None).unwrap();
        let oc_claude = opencode
            .models
            .iter()
            .find(|m| m.id == "claude-sonnet-5-5")
            .unwrap();
        assert_eq!(oc_claude.protocol, BuiltinProtocol::AnthropicMessages);
        assert_eq!(
            oc_claude.base_url.as_deref(),
            Some("https://opencode.ai/inference/anthropic/v1")
        );
        assert_eq!(oc_claude.efforts, vec!["low", "medium", "high", "max"]);
        assert_eq!(oc_claude.default_effort, None);
        let oc_haiku_45 = opencode
            .models
            .iter()
            .find(|m| m.id == "claude-haiku-4-5")
            .unwrap();
        assert!(oc_haiku_45.efforts.is_empty());

        let mistral = builtin_runtime_for("mistral", &plain_key, None).unwrap();
        assert_eq!(mistral.protocol, BuiltinProtocol::OpenAiCompletion);
        assert_eq!(mistral.base_url, "https://api.mistral.ai/v1");

        let vertex = builtin_runtime_for("google-vertex", &plain_key, None).unwrap();
        assert_eq!(vertex.protocol, BuiltinProtocol::GoogleGemini);
        assert_eq!(
            vertex.base_url,
            "https://aiplatform.googleapis.com/v1/publishers/google"
        );
        let v_g4 = vertex
            .models
            .iter()
            .find(|m| m.id == "gemini-4-argon")
            .unwrap();
        assert_eq!(v_g4.efforts, vec!["low", "medium", "high"]);
        assert_eq!(v_g4.default_effort, None);

        // Azure normalization and cred.env resolution.
        assert_eq!(
            normalize_azure_endpoint("my-res").unwrap(),
            "https://my-res.openai.azure.com/openai/v1"
        );
        assert_eq!(
            normalize_azure_endpoint("https://my-res.openai.azure.com").unwrap(),
            "https://my-res.openai.azure.com/openai/v1"
        );
        assert_eq!(
            normalize_azure_endpoint("https://my-res.cognitiveservices.azure.com/openai").unwrap(),
            "https://my-res.cognitiveservices.azure.com/openai/v1"
        );
        assert_eq!(
            normalize_azure_endpoint("http://127.0.0.1:8080/openai/v1").unwrap(),
            "http://127.0.0.1:8080/openai/v1"
        );
        assert!(normalize_azure_endpoint("http://evil.example.com").is_err());

        let azure_cred = StoredCredential::ApiKey {
            key: "az-key".into(),
            env: BTreeMap::from([("AZURE_OPENAI_RESOURCE_NAME".into(), "demo-res".into())]),
        };
        let azure_rt = builtin_runtime_for("azure", &azure_cred, None).unwrap();
        assert_eq!(
            azure_rt.base_url,
            "https://demo-res.openai.azure.com/openai/v1"
        );
        assert_eq!(azure_rt.protocol, BuiltinProtocol::OpenAiResponses);
        assert!(
            azure_rt
                .models
                .iter()
                .any(|m| m.id == "deepseek-v4-pro"
                    && m.protocol == BuiltinProtocol::OpenAiCompletion)
        );

        // Cloudflare substitution and validation.
        let cf_cred = StoredCredential::ApiKey {
            key: "cf-key".into(),
            env: BTreeMap::from([
                ("CLOUDFLARE_ACCOUNT_ID".into(), "acct_123".into()),
                ("CLOUDFLARE_GATEWAY_ID".into(), "gw-1".into()),
            ]),
        };
        let cf_workers = builtin_runtime_for("cloudflare-workers-ai", &cf_cred, None).unwrap();
        assert_eq!(
            cf_workers.base_url,
            "https://api.cloudflare.com/client/v4/accounts/acct_123/ai/v1"
        );
        let cf_gw = builtin_runtime_for("cloudflare-ai-gateway", &cf_cred, None).unwrap();
        assert_eq!(
            cf_gw.base_url,
            "https://gateway.ai.cloudflare.com/v1/acct_123/gw-1/compat"
        );
        let cf_claude = cf_gw
            .models
            .iter()
            .find(|m| m.id == "claude-sonnet-5-5")
            .unwrap();
        assert_eq!(
            cf_claude.base_url.as_deref(),
            Some("https://gateway.ai.cloudflare.com/v1/acct_123/gw-1/anthropic/v1")
        );
        assert!(validate_cloudflare_id("../evil", "id").is_err());
        assert!(validate_cloudflare_id("a/b", "id").is_err());

        // Protocol-aware headers.
        let az_hdrs = build_request_headers_for_protocol(
            "azure",
            &azure_cred,
            Some("gpt-6.2-sol"),
            Some(BuiltinProtocol::OpenAiResponses),
        )
        .unwrap();
        assert_eq!(az_hdrs["api-key"], "az-key");
        assert!(az_hdrs.get(AUTHORIZATION).is_none());

        let cf_hdrs = build_request_headers_for_protocol(
            "cloudflare-ai-gateway",
            &cf_cred,
            Some("claude-sonnet-5-5"),
            Some(BuiltinProtocol::AnthropicMessages),
        )
        .unwrap();
        assert_eq!(cf_hdrs["cf-aig-authorization"], "Bearer cf-key");
        assert_eq!(cf_hdrs["anthropic-version"], "2023-06-01");

        let custom_ant = build_request_headers_for_protocol(
            "custom-ant",
            &plain_key,
            Some("claude-x"),
            Some(BuiltinProtocol::AnthropicMessages),
        )
        .unwrap();
        assert_eq!(custom_ant["x-api-key"], "sk-test-123");
        assert_eq!(custom_ant["anthropic-version"], "2023-06-01");

        let custom_gem = build_request_headers_for_protocol(
            "google-vertex",
            &plain_key,
            Some("gemini-4-argon"),
            Some(BuiltinProtocol::GoogleGemini),
        )
        .unwrap();
        assert_eq!(custom_gem["x-goog-api-key"], "sk-test-123");

        let or_ant = build_request_headers_for_protocol(
            "openrouter",
            &plain_key,
            Some("anthropic/claude-sonnet-5.5"),
            Some(BuiltinProtocol::AnthropicMessages),
        )
        .unwrap();
        assert_eq!(or_ant[AUTHORIZATION], "Bearer sk-test-123");
        assert_eq!(or_ant["anthropic-version"], "2023-06-01");
    }
}
