//! User-owned model connections. No network work happens on the startup path.
use crate::auth::{AuthStore, BuiltinModelSpec, BuiltinProtocol, BuiltinProviderRuntime};
use crate::protocol::{Choice, Model, Route};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Url,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, env, fs, io::ErrorKind, path::Path};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Protocol {
    #[default]
    #[serde(rename = "openai-completion")]
    Completion,
    #[serde(rename = "openai-responses")]
    Responses,
    #[serde(rename = "anthropic-messages")]
    Anthropic,
    #[serde(rename = "google-gemini")]
    Gemini,
    #[serde(rename = "google-interactions")]
    GoogleInteractions,
}

pub(super) const MAX_CATALOG: usize = 1024;
pub(super) const MAX_EFFORTS: usize = 32;
pub(super) const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Metadata {
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub supports_tool_use: bool,
    pub supports_vision: bool,
    pub default_effort: Option<String>,
    // An explicit empty object disables discovery for this model.
    reasoning_efforts: Option<serde_json::Map<String, Value>>,
    #[serde(skip)]
    pub protocol_override: Option<Protocol>,
    #[serde(skip)]
    pub base_url_override: Option<String>,
}

impl Default for Metadata {
    fn default() -> Self {
        Self {
            context_window: None,
            max_output_tokens: None,
            supports_tool_use: true,
            supports_vision: true,
            default_effort: None,
            reasoning_efforts: None,
            protocol_override: None,
            base_url_override: None,
        }
    }
}

fn enabled() -> bool {
    true
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    #[serde(default)]
    pub protocol: Protocol,
    pub base_url: String,
    pub api_key_env: Option<String>,
    pub default_model: Option<String>,
    #[serde(default)]
    pub fetch_models: bool,
    #[serde(default)]
    pub only_configured_models: bool,
    #[serde(default = "enabled")]
    pub stream_usage: bool,
    #[serde(default = "enabled")]
    pub send_tool_choice: bool,
    #[serde(default)]
    pub model_metadata: BTreeMap<String, Metadata>,
    #[serde(skip)]
    pub auth_provider: Option<String>,
    #[serde(skip)]
    pub codex_mode: bool,
    #[serde(skip)]
    pub claude_code_oauth: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registry {
    pub providers: BTreeMap<String, Definition>,
}

pub(super) fn read_json(path: &Path) -> Result<Option<Value>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("cannot read model configuration"),
    };
    ensure!(
        bytes.len() <= MAX_CONFIG_BYTES,
        "model configuration exceeds 4 MiB"
    );
    Ok(Some(serde_json::from_slice(&bytes).map_err(|e| {
        anyhow::anyhow!(
            "invalid model configuration at line {}, column {}",
            e.line(),
            e.column()
        )
    })?))
}

pub(super) fn validate_model(protocol: Protocol, id: &str) -> Result<()> {
    if matches!(protocol, Protocol::Gemini | Protocol::GoogleInteractions) {
        ensure!(
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                && !matches!(id, "." | ".."),
            "use a bare Gemini model ID"
        );
    }
    ensure!(
        !id.is_empty()
            && id.len() <= 256
            && !id.chars().any(|c| c.is_control() || c.is_whitespace()),
        "expected a model ID of 1 to 256 bytes"
    );
    Ok(())
}

pub(super) fn validate_effort(level: &str) -> Result<()> {
    ensure!(
        !level.is_empty()
            && level.len() <= 32
            && level
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid thinking level"
    );
    Ok(())
}

pub(super) fn base_url(base: &str) -> Result<String> {
    ensure!(
        base.len() <= 2048 && !base.chars().any(|ch| ch.is_whitespace() || ch.is_control()),
        "invalid provider.base_url"
    );
    let url = Url::parse(base).map_err(|_| anyhow::anyhow!("invalid provider.base_url"))?;
    ensure!(
        url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "provider.base_url must not contain credentials, a query or a fragment"
    );
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && local),
        "use HTTPS for providers outside localhost"
    );
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

impl Registry {
    pub fn load(dir: &Path) -> Result<Self> {
        let mut registry = Self::configured(dir)?;
        let cache = Self::cache(dir, &registry)?;
        registry.apply_cache(&cache)?;
        Ok(registry)
    }

    pub(super) fn cache(dir: &Path, registry: &Self) -> Result<Value> {
        if registry.providers.values().any(|def| def.fetch_models) {
            Ok(read_json(&dir.join("models-cache.json"))?.unwrap_or_default())
        } else {
            Ok(Value::Null)
        }
    }

    pub(super) fn apply_cache(&mut self, cache: &Value) -> Result<()> {
        for (name, def) in &mut self.providers {
            if def.fetch_models {
                let entry = &cache[name];
                if entry["identity"] == def.identity()
                    && let Some(ids) = entry["models"].as_array()
                {
                    for id in ids.iter().filter_map(Value::as_str) {
                        if def.only_configured_models && !def.model_metadata.contains_key(id) {
                            continue;
                        }
                        validate_model(def.protocol, id)?;
                        let meta = def.model_metadata.entry(id.into()).or_default();
                        meta.discover_efforts(def.protocol, &entry["reasoning_levels"][id])?;
                    }
                    ensure!(
                        def.model_metadata.len() <= MAX_CATALOG,
                        "too many models for {name}"
                    );
                }
            }
            for (id, meta) in &def.model_metadata {
                if let Some(level) = &meta.default_effort {
                    ensure!(
                        meta.effort_fields(level).is_some(),
                        "unknown default_effort for {name}/{id}"
                    );
                }
            }
        }
        Ok(())
    }

    pub fn configured_models_json(dir: &Path) -> Result<Option<Self>> {
        let Some(raw) = read_json(&dir.join("models.json"))? else {
            return Ok(None);
        };
        let mut registry: Self = serde_json::from_value(raw).map_err(|_| anyhow::anyhow!(
            "invalid models.json. Check provider fields and protocol (openai-completion, openai-responses, anthropic-messages, google-gemini, google-interactions)"
        ))?;
        ensure!(
            (1..=64).contains(&registry.providers.len()),
            "expected 1 to 64 providers"
        );
        for (name, def) in &mut registry.providers {
            crate::protocol::validate_id(name).context("invalid provider name")?;
            def.base_url = base_url(&def.base_url)?;
            if let Some(key) = &def.api_key_env {
                ensure!(
                    !key.is_empty()
                        && key.len() <= 128
                        && !key.as_bytes()[0].is_ascii_digit()
                        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                    "api_key_env must name an environment variable"
                );
            }
            ensure!(
                def.model_metadata.len() <= MAX_CATALOG,
                "too many models for {name}"
            );
            for (id, meta) in &def.model_metadata {
                validate_model(meta.protocol_override.unwrap_or(def.protocol), id)?;
                meta.validate(def.protocol, name, id)?;
            }
            if let Some(default) = &def.default_model {
                let default_proto = def.protocol_for(default);
                validate_model(default_proto, default)?;
                ensure!(
                    def.fetch_models || def.model_metadata.contains_key(default),
                    "unknown default model for {name}"
                );
            }
        }
        Ok(Some(registry))
    }

    pub(super) fn configured_optional(
        dir: &Path,
        frozen_keys: Option<&BTreeMap<String, String>>,
    ) -> Result<Option<Self>> {
        Self::configured_from(dir, |id, var| {
            frozen_keys.is_some_and(|keys| keys.contains_key(id)) || env::var(var).is_ok()
        })
    }

    pub(super) fn configured_from(
        dir: &Path,
        has_key: impl Fn(&str, &str) -> bool,
    ) -> Result<Option<Self>> {
        let mut registry = Self::configured_models_json(dir)?.unwrap_or(Self {
            providers: BTreeMap::new(),
        });
        let creds = AuthStore::read(dir)?;
        let test_oauth_base = crate::auth::pkce::test_oauth_base_url()?;
        for (id, cred) in &creds {
            if let Some(existing) = registry.providers.get_mut(id) {
                let has_env_key = existing
                    .api_key_env
                    .as_deref()
                    .is_some_and(|var| has_key(id, var));
                if !has_env_key {
                    existing.auth_provider = Some(id.clone());
                }
            } else if let Some(runtime) =
                crate::auth::builtin_runtime_for(id, cred, test_oauth_base.as_deref())
            {
                let def = Definition::from_builtin(runtime)?;
                registry.providers.insert(id.clone(), def);
            }
        }
        if registry.providers.is_empty() {
            return Ok(None);
        }
        Ok(Some(registry))
    }

    pub(super) fn configured_with_keys(
        dir: &Path,
        frozen_keys: Option<&BTreeMap<String, String>>,
    ) -> Result<Self> {
        let Some(registry) = Self::configured_optional(dir, frozen_keys)? else {
            bail!("configure providers in models.json");
        };
        Ok(registry)
    }

    // Refresh must also work before a configured default has been fetched.
    pub fn configured(dir: &Path) -> Result<Self> {
        Self::configured_with_keys(dir, None)
    }
}

impl Metadata {
    pub fn levels(&self) -> Vec<String> {
        self.reasoning_efforts
            .as_ref()
            .map(|fields| fields.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn effort_fields(&self, level: &str) -> Option<&Value> {
        self.reasoning_efforts.as_ref()?.get(level)
    }

    fn discover_efforts(&mut self, protocol: Protocol, levels: &Value) -> Result<()> {
        let Some(levels) = levels.as_array() else {
            return Ok(());
        };
        if self.reasoning_efforts.is_some() {
            return Ok(());
        }
        ensure!(
            levels.len() <= MAX_EFFORTS,
            "too many cached thinking levels"
        );
        let protocol = self.protocol_override.unwrap_or(protocol);
        let mut fields = serde_json::Map::new();
        // A catalog may advertise names only. The protocol determines the request shape.
        for level in levels.iter().filter_map(Value::as_str) {
            validate_effort(level)?;
            let params = match protocol {
                Protocol::Completion => serde_json::json!({"reasoning_effort":level}),
                Protocol::Responses => serde_json::json!({"reasoning":{"effort":level}}),
                Protocol::GoogleInteractions => serde_json::json!({
                    "generation_config": {
                        "thinking_level": level,
                        "thinking_summaries": "auto",
                    }
                }),
                Protocol::Gemini | Protocol::Anthropic => return Ok(()),
            };
            fields.insert(level.into(), params);
        }
        self.reasoning_efforts = Some(fields);
        Ok(())
    }

    fn validate(&self, protocol: Protocol, provider: &str, model: &str) -> Result<()> {
        let protocol = self.protocol_override.unwrap_or(protocol);
        ensure!(
            self.context_window != Some(0) && self.max_output_tokens != Some(0),
            "model token limits must be positive"
        );
        if let Some(level) = &self.default_effort {
            validate_effort(level)?;
        }
        let Some(efforts) = &self.reasoning_efforts else {
            return Ok(());
        };
        let protected = protected_fields(protocol);
        for (level, fields) in efforts {
            let path = format_args!(
                "providers.{provider}.model_metadata.{model}.reasoning_efforts.{level}"
            );
            validate_effort(level).map_err(|err| anyhow::anyhow!("{path}: {err}"))?;
            ensure!(fields.is_object(), "{path} must be a JSON object");
            for field in COMMON_PROTECTED.iter().chain(protected) {
                check_protected_path(fields, field, path)?;
            }
        }
        Ok(())
    }
}

const COMMON_PROTECTED: &[&str] = &[
    "model",
    "messages",
    "input",
    "tools",
    "tool_choice",
    "stream",
    "stream_options",
];

fn protected_fields(protocol: Protocol) -> &'static [&'static str] {
    match protocol {
        Protocol::Completion => &["max_completion_tokens"],
        Protocol::Responses => &[
            "instructions",
            "store",
            "include",
            "parallel_tool_calls",
            "max_output_tokens",
        ],
        Protocol::Anthropic => &["system", "max_tokens"],
        Protocol::Gemini => &[
            "contents",
            "systemInstruction",
            "generationConfig.maxOutputTokens",
            "toolConfig.functionCallingConfig.mode",
        ],
        Protocol::GoogleInteractions => &[
            "system_instruction",
            "store",
            "generation_config.tool_choice",
            "generation_config.max_output_tokens",
        ],
    }
}

// Only split xh's static paths. A non-object ancestor would replace the protected subtree.
fn check_protected_path(fields: &Value, field: &str, path: std::fmt::Arguments<'_>) -> Result<()> {
    let (key, rest) = field.split_once('.').unwrap_or((field, ""));
    let Some(value) = fields.get(key) else {
        return Ok(());
    };
    ensure!(!rest.is_empty(), "{path}.{key} is controlled by xh");
    ensure!(value.is_object(), "{path}.{key} must be a JSON object");
    check_protected_path(value, rest, format_args!("{path}.{key}"))
}

impl Definition {
    fn from_builtin(runtime: BuiltinProviderRuntime) -> Result<Self> {
        let provider_protocol = from_builtin_protocol(runtime.protocol);
        let normalized_base = base_url(&runtime.base_url)?;
        let mut model_metadata = BTreeMap::new();
        for spec in runtime.models {
            let model_protocol = from_builtin_protocol(spec.protocol);
            validate_model(model_protocol, &spec.id)?;
            let mut meta = builtin_model_metadata(&spec, provider_protocol)?;
            if let Some(model_base) = spec.base_url.as_deref() {
                let normalized = base_url(model_base)?;
                meta.base_url_override = (normalized != normalized_base).then_some(normalized);
            }
            meta.validate(provider_protocol, &runtime.provider_id, &spec.id)?;
            model_metadata.insert(spec.id, meta);
        }
        ensure!(
            model_metadata.len() <= MAX_CATALOG,
            "too many models for {}",
            runtime.provider_id
        );
        let default_model = (!runtime.default_model.is_empty()).then_some(runtime.default_model);
        let def = Self {
            protocol: provider_protocol,
            base_url: normalized_base,
            api_key_env: None,
            default_model,
            fetch_models: runtime.fetch_models,
            only_configured_models: false,
            stream_usage: true,
            send_tool_choice: true,
            model_metadata,
            auth_provider: Some(runtime.provider_id),
            codex_mode: runtime.codex_mode,
            claude_code_oauth: runtime.claude_code_oauth,
        };
        if let Some(default) = &def.default_model {
            validate_model(def.protocol_for(default), default)?;
            ensure!(
                def.fetch_models || def.model_metadata.contains_key(default),
                "unknown default model"
            );
        }
        Ok(def)
    }

    pub fn identity(&self) -> String {
        format!(
            "{:?}:{}:{}",
            self.protocol,
            self.api_key_env
                .as_deref()
                .or(self.auth_provider.as_deref())
                .unwrap_or_default(),
            self.base_url
        )
    }

    pub fn protocol_for(&self, model: &str) -> Protocol {
        self.model_metadata
            .get(model)
            .and_then(|meta| meta.protocol_override)
            .unwrap_or(self.protocol)
    }

    pub fn endpoint_with_base(&self, base: &str, model: &str) -> String {
        let base = base.trim_end_matches('/');
        match self.protocol_for(model) {
            Protocol::Completion => format!("{base}/chat/completions"),
            Protocol::Responses => format!("{base}/responses"),
            Protocol::Anthropic => {
                if self.auth_provider.as_deref() == Some("github-copilot") && !base.ends_with("/v1")
                {
                    format!("{base}/v1/messages")
                } else {
                    format!("{base}/messages")
                }
            }
            Protocol::Gemini => format!("{base}/models/{model}:streamGenerateContent?alt=sse"),
            Protocol::GoogleInteractions => format!("{base}/interactions:createPerUserQuota"),
        }
    }

    pub fn endpoint(&self, model: &str) -> String {
        let base = self
            .model_metadata
            .get(model)
            .and_then(|meta| meta.base_url_override.as_deref())
            .unwrap_or(&self.base_url);
        self.endpoint_with_base(base, model)
    }

    pub(super) fn model_id<'a>(&'a self, model: Option<&'a str>) -> Result<&'a str> {
        model
            .or(self.default_model.as_deref())
            .or_else(|| self.model_metadata.keys().next().map(String::as_str))
            .context("no models declared. Configure model_metadata or run xh models refresh")
    }

    pub fn route(&self, provider: &str, model: Option<&str>) -> Result<Route> {
        let id = self.model_id(model)?;
        self.metadata(id)?;
        Ok(Route {
            provider: provider.into(),
            selected_from: None,
            endpoint: self.endpoint(id),
            model: id.to_owned(),
        })
    }

    pub fn metadata(&self, id: &str) -> Result<&Metadata> {
        self.model_metadata
            .get(id)
            .context("Model unavailable in this profile")
    }

    pub fn models(&self, provider: &str) -> Vec<Model> {
        let mut models: Vec<_> = self
            .model_metadata
            .iter()
            .map(|(id, meta)| Model {
                provider: provider.to_owned(),
                id: id.clone(),
                context_window: meta.context_window,
                efforts: meta.levels(),
            })
            .collect();
        models.sort_by(|a, b| {
            a.id.to_ascii_lowercase()
                .cmp(&b.id.to_ascii_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        models
    }

    pub fn choose(&self, model: &str, effort: Option<&str>) -> Result<Choice> {
        let meta = self.metadata(model)?;
        let level = effort.or(meta.default_effort.as_deref());
        if level.is_some_and(|level| meta.effort_fields(level).is_none()) {
            if self.fetch_models && meta.reasoning_efforts.is_none() {
                anyhow::bail!(
                    "No thinking levels for {model}. Run 'xh models refresh' or configure reasoning_efforts"
                );
            }
            anyhow::bail!("Unsupported thinking level for this model");
        }
        Ok(Choice {
            provider: None,
            model: model.into(),
            effort: level.map(str::to_owned),
        })
    }

    pub fn headers(&self) -> Result<HeaderMap> {
        let key = self
            .api_key_env
            .as_ref()
            .map(|name| env::var(name).with_context(|| format!("set {name} before starting xh")))
            .transpose()?;
        self.headers_for(key.as_deref())
    }

    pub fn headers_for(&self, key: Option<&str>) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        if self.protocol == Protocol::Anthropic {
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        }
        if let Some(name) = &self.api_key_env {
            let Some(key) = key else {
                if self.auth_provider.is_some() {
                    return Ok(headers);
                }
                bail!("set {name} before starting xh");
            };
            ensure!(
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()),
                "invalid API key in {name}"
            );
            let (header, value) = match self.protocol {
                Protocol::Anthropic => ("x-api-key", key.to_owned()),
                Protocol::Gemini => ("x-goog-api-key", key.to_owned()),
                _ => (AUTHORIZATION.as_str(), format!("Bearer {key}")),
            };
            let mut value = HeaderValue::from_str(&value).context("invalid API key")?;
            value.set_sensitive(true);
            headers.insert(
                reqwest::header::HeaderName::from_bytes(header.as_bytes())?,
                value,
            );
        }
        Ok(headers)
    }
}

fn from_builtin_protocol(protocol: BuiltinProtocol) -> Protocol {
    match protocol {
        BuiltinProtocol::OpenAiCompletion => Protocol::Completion,
        BuiltinProtocol::OpenAiResponses => Protocol::Responses,
        BuiltinProtocol::AnthropicMessages => Protocol::Anthropic,
        BuiltinProtocol::GoogleGemini => Protocol::Gemini,
        BuiltinProtocol::GoogleInteractions => Protocol::GoogleInteractions,
    }
}

fn builtin_model_metadata(
    spec: &BuiltinModelSpec,
    provider_protocol: Protocol,
) -> Result<Metadata> {
    let model_protocol = from_builtin_protocol(spec.protocol);
    let mut efforts = Map::new();
    match spec.protocol {
        BuiltinProtocol::OpenAiCompletion => {
            for level in &spec.efforts {
                validate_effort(level)?;
                efforts.insert(level.clone(), json!({"reasoning_effort": level}));
            }
        }
        BuiltinProtocol::OpenAiResponses => {
            for level in &spec.efforts {
                validate_effort(level)?;
                efforts.insert(level.clone(), json!({"reasoning": {"effort": level}}));
            }
        }
        BuiltinProtocol::GoogleInteractions => {
            for level in &spec.efforts {
                validate_effort(level)?;
                efforts.insert(
                    level.clone(),
                    json!({
                        "generation_config": {
                            "thinking_level": level,
                            "thinking_summaries": "auto",
                        }
                    }),
                );
            }
        }
        BuiltinProtocol::GoogleGemini => {
            for level in &spec.efforts {
                validate_effort(level)?;
                efforts.insert(
                    level.clone(),
                    json!({"generationConfig": {"thinkingConfig": {"thinkingLevel": level}}}),
                );
            }
        }
        BuiltinProtocol::AnthropicMessages => {
            if crate::auth::models::is_adaptive_anthropic_model(&spec.id) {
                let is_4_6 = spec.id.contains("4-6") || spec.id.contains("4.6");
                for level in &spec.efforts {
                    validate_effort(level)?;
                    let mapped = if level == "xhigh" && is_4_6 {
                        "max"
                    } else {
                        level.as_str()
                    };
                    efforts.insert(
                        level.clone(),
                        json!({
                            "thinking": {"type": "adaptive"},
                            "output_config": {"effort": mapped},
                        }),
                    );
                }
            }
        }
    }
    let default_effort = spec
        .default_effort
        .as_ref()
        .filter(|level| efforts.contains_key(*level))
        .cloned();
    Ok(Metadata {
        context_window: spec.context_window,
        max_output_tokens: spec.max_output_tokens,
        supports_tool_use: true,
        supports_vision: true,
        default_effort,
        reasoning_efforts: Some(efforts),
        protocol_override: (model_protocol != provider_protocol).then_some(model_protocol),
        base_url_override: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(efforts: Value) -> Metadata {
        serde_json::from_value(json!({"reasoning_efforts": efforts})).unwrap()
    }

    #[test]
    fn only_the_effective_protocols_own_paths_are_protected() {
        let mut meta = metadata(json!({"high": {
            "generationConfig": {"temperature": 0.5},
            "generationConfig.maxOutputTokens": 2,
            "toolConfig": {"functionCallingConfig": {"allowedFunctionNames": ["read"]}},
            "custom_config": {"model": "nested", "tools": [], "stream": false},
            "max_tokens": 1
        }}));
        meta.validate(Protocol::Gemini, "lab", "demo").unwrap();
        meta.protocol_override = Some(Protocol::Anthropic);
        let err = meta.validate(Protocol::Gemini, "lab", "demo").unwrap_err();
        assert!(err.to_string().contains("high.max_tokens"));
    }

    #[test]
    fn identifies_the_conflicting_field_or_ancestor() {
        for (protocol, fields, path) in [
            (
                Protocol::Completion,
                json!({"max_completion_tokens": 1}),
                "max_completion_tokens",
            ),
            (Protocol::Responses, json!({"store": true}), "store"),
            (
                Protocol::Gemini,
                json!({"generationConfig": {"maxOutputTokens": 1}}),
                "generationConfig.maxOutputTokens",
            ),
            (
                Protocol::Gemini,
                json!({"toolConfig": {"functionCallingConfig": []}}),
                "toolConfig.functionCallingConfig",
            ),
            (
                Protocol::GoogleInteractions,
                json!({"generation_config": "private-value"}),
                "generation_config",
            ),
        ] {
            let meta = metadata(json!({"high": fields}));
            let err = meta
                .validate(protocol, "lab", "demo")
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(&format!(
                    "providers.lab.model_metadata.demo.reasoning_efforts.high.{path} "
                )),
                "{err}"
            );
            assert!(!err.contains("private-value"));
        }
    }
}
