//! Built-in subscription provider inference definitions, model catalogs, and header builders.
use crate::auth::{
    catalog::{
        COPILOT_EDITOR_VERSION, COPILOT_INTEGRATION_ID, COPILOT_PLUGIN_VERSION, COPILOT_USER_AGENT,
        copilot_base_url_from_token,
    },
    store::StoredCredential,
};
use anyhow::{Context, Result, ensure};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use serde_json::Value;
use std::collections::BTreeSet;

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
            context_window: Some(self.context_window),
            max_output_tokens: self.max_output_tokens,
            efforts: self.efforts.iter().map(|s| (*s).to_owned()).collect(),
            default_effort: self.default_effort.map(str::to_owned),
        }
    }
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
            StoredCredential::ApiKey { .. } => Some(BuiltinProviderRuntime {
                provider_id: "google".into(),
                protocol: BuiltinProtocol::GoogleGemini,
                base_url: test_oauth_base
                    .map(|b| format!("{b}/google/v1beta"))
                    .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta".into()),
                default_model: "gemini-4-neon".into(),
                fetch_models: false,
                codex_mode: false,
                claude_code_oauth: false,
                models: GOOGLE_GEMINI_MODELS
                    .iter()
                    .map(StaticModel::to_spec)
                    .collect(),
            }),
        },
        _ => None,
    }
}

/// Builds per-request HTTP headers for a built-in provider + credential.
pub(crate) fn build_request_headers(
    provider_id: &str,
    cred: &StoredCredential,
    model_id: Option<&str>,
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
        ("anthropic", StoredCredential::ApiKey { key }) => {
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
        | ("github-copilot", StoredCredential::ApiKey { key: access }) => {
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
            let is_claude = model_id.is_some_and(|m| m.starts_with("claude-"));
            if is_claude {
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
        }
        ("vercel-gateway", StoredCredential::Oauth { access, .. })
        | ("vercel-gateway", StoredCredential::ApiKey { key: access }) => {
            insert_sensitive_bearer(&mut headers, access)?;
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        }
        ("google", StoredCredential::ApiKey { key }) => {
            insert_sensitive_header(&mut headers, "x-goog-api-key", key)?;
        }
        ("google", StoredCredential::Oauth { access, .. }) => {
            insert_sensitive_bearer(&mut headers, access)?;
        }
        (_, StoredCredential::Oauth { access, .. })
        | (_, StoredCredential::ApiKey { key: access }) => {
            insert_sensitive_bearer(&mut headers, access)?;
        }
    }
    Ok(headers)
}

fn insert_sensitive_bearer(headers: &mut HeaderMap, token: &str) -> Result<()> {
    ensure!(
        !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()),
        "invalid bearer credential"
    );
    let mut val =
        HeaderValue::from_str(&format!("Bearer {token}")).context("invalid bearer token")?;
    val.set_sensitive(true);
    headers.insert(AUTHORIZATION, val);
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
}
