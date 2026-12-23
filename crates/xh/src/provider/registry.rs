//! User-owned model connections. No network work happens on the startup path.
use crate::protocol::{Choice, Model, Route};
use anyhow::{Context, Result, ensure};
use reqwest::{
    Url,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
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
    if protocol == Protocol::Gemini {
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

    // Refresh must also work before a configured default has been fetched.
    pub fn configured(dir: &Path) -> Result<Self> {
        let raw =
            read_json(&dir.join("models.json"))?.context("configure providers in models.json")?;
        let mut registry: Self = serde_json::from_value(raw).map_err(|_| anyhow::anyhow!(
            "invalid models.json. Check provider fields and protocol (openai-completion, openai-responses, anthropic-messages, google-gemini)"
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
                validate_model(def.protocol, id)?;
                meta.validate(def.protocol)?;
            }
            if let Some(default) = &def.default_model {
                validate_model(def.protocol, default)?;
                ensure!(
                    def.fetch_models || def.model_metadata.contains_key(default),
                    "unknown default model for {name}"
                );
            }
        }
        Ok(registry)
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
        let mut fields = serde_json::Map::new();
        // A catalog may advertise names only. The protocol determines the request shape.
        for level in levels.iter().filter_map(Value::as_str) {
            validate_effort(level)?;
            let params = match protocol {
                Protocol::Completion => serde_json::json!({"reasoning_effort":level}),
                Protocol::Responses => serde_json::json!({"reasoning":{"effort":level}}),
                Protocol::Gemini | Protocol::Anthropic => return Ok(()),
            };
            fields.insert(level.into(), params);
        }
        self.reasoning_efforts = Some(fields);
        Ok(())
    }

    fn validate(&self, protocol: Protocol) -> Result<()> {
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
        for (level, value) in efforts {
            validate_effort(level)?;
            let fields = value
                .as_object()
                .context("reasoning_efforts must map names to request objects")?;
            for (field, value) in fields {
                let valid = match protocol {
                    Protocol::Completion => matches!(
                        field.as_str(),
                        "reasoning_effort"
                            | "reasoning"
                            | "thinking"
                            | "enable_thinking"
                            | "chat_template_kwargs"
                    ),
                    Protocol::Responses => field == "reasoning",
                    Protocol::Anthropic => matches!(field.as_str(), "thinking" | "output_config"),
                    Protocol::Gemini => {
                        field == "generationConfig"
                            && value
                                .as_object()
                                .is_some_and(|obj| obj.keys().all(|k| k == "thinkingConfig"))
                    }
                };
                ensure!(
                    valid,
                    "unsupported reasoning field. Model, messages, tools and transport are controlled by xh"
                );
            }
        }
        Ok(())
    }
}

impl Definition {
    pub fn identity(&self) -> String {
        format!(
            "{:?}:{}:{}",
            self.protocol,
            self.api_key_env.as_deref().unwrap_or_default(),
            self.base_url
        )
    }

    pub fn endpoint(&self, model: &str) -> String {
        let base = &self.base_url;
        match self.protocol {
            Protocol::Completion => format!("{base}/chat/completions"),
            Protocol::Responses => format!("{base}/responses"),
            Protocol::Anthropic => format!("{base}/messages"),
            Protocol::Gemini => format!("{base}/models/{model}:streamGenerateContent?alt=sse"),
        }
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

    pub fn models(&self, selected: &str) -> Vec<Model> {
        let mut models: Vec<_> = self
            .model_metadata
            .iter()
            .map(|(id, meta)| Model {
                id: id.clone(),
                context_window: meta.context_window,
                efforts: meta.levels(),
            })
            .collect();
        models.sort_by_key(|m| m.id != selected);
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
            let key = key.with_context(|| format!("set {name} before starting xh"))?;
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
