//! Inspect configured providers and models, and refresh cached model lists.

use super::registry::{
    Definition, MAX_CATALOG, MAX_EFFORTS, Protocol, Registry, read_json, validate_effort,
    validate_model,
};
use crate::{
    protocol::{Request, safe_text},
    transport::{Profile, rpc},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Args, Subcommand};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::Path,
};

const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MODELS: usize = 1000;

#[derive(Args)]
pub(crate) struct ModelsArgs {
    /// Limit the listing or refresh to one provider.
    #[arg(long)]
    provider: Option<String>,
    #[command(subcommand)]
    action: Option<ModelsCommand>,
}

#[derive(Subcommand)]
enum ModelsCommand {
    /// Fetch model lists from providers with fetch_models enabled.
    Refresh {
        /// Limit the refresh to one provider.
        #[arg(long)]
        provider: Option<String>,
    },
}

pub(crate) enum Action {
    Providers,
    Models(ModelsArgs),
    Doctor,
}

pub(crate) async fn run(dir: &Path, action: Action, json: bool) -> Result<()> {
    match action {
        Action::Providers => providers(dir, json),
        Action::Models(args) => match args.action {
            Some(ModelsCommand::Refresh { provider }) => {
                refresh(dir, provider.or(args.provider).as_deref(), json).await
            }
            None => list_models(dir, args.provider.as_deref(), json),
        },
        Action::Doctor => doctor(dir, json),
    }
}

fn doctor(dir: &Path, json: bool) -> Result<()> {
    super::check_models(dir)?;
    let mut out = io::stdout().lock();
    if json {
        writeln!(
            out,
            "{}",
            serde_json::to_string(&serde_json::json!({"ok": true}))?
        )?;
    } else {
        writeln!(out, "Models configuration OK.")?;
    }
    Ok(())
}

fn providers(dir: &Path, json: bool) -> Result<()> {
    let registry = Registry::load(dir)?;
    let mut out = io::stdout().lock();
    if json {
        let mut list = Vec::with_capacity(registry.providers.len());
        for (name, def) in &registry.providers {
            list.push(serde_json::json!({
                "id": name,
                "protocol": protocol_name(def.protocol)?,
                "base_url": &def.base_url,
                "fetch_models": def.fetch_models,
            }));
        }
        writeln!(
            out,
            "{}",
            serde_json::to_string(&serde_json::json!({"providers": list}))?
        )?;
    } else if registry.providers.is_empty() {
        writeln!(out, "No providers configured.")?;
    } else {
        for (name, def) in &registry.providers {
            writeln!(
                out,
                "{}  {}  {}",
                safe_text(name),
                protocol_name(def.protocol)?,
                safe_text(&def.base_url)
            )?;
        }
    }
    Ok(())
}

fn list_models(dir: &Path, filter: Option<&str>, json: bool) -> Result<()> {
    let registry = Registry::load(dir)?;
    if let Some(name) = filter {
        ensure!(
            registry.providers.contains_key(name),
            "unknown provider: {name}"
        );
    }
    let mut entries = Vec::new();
    let mut lines = Vec::new();
    for (name, def) in &registry.providers {
        if filter.is_some_and(|want| want != name.as_str()) {
            continue;
        }
        for (id, meta) in &def.model_metadata {
            let mut entry = Map::new();
            entry.insert("provider".into(), Value::String(name.clone()));
            entry.insert("id".into(), Value::String(id.clone()));
            if let Some(window) = meta.context_window {
                entry.insert("context_window".into(), Value::from(window));
            }
            if let Some(max) = meta.max_output_tokens {
                entry.insert("max_output_tokens".into(), Value::from(max));
            }
            entry.insert(
                "supports_tool_use".into(),
                Value::from(meta.supports_tool_use),
            );
            entry.insert("supports_vision".into(), Value::from(meta.supports_vision));
            let efforts = meta.levels();
            if !efforts.is_empty() {
                entry.insert("reasoning_efforts".into(), serde_json::to_value(efforts)?);
            }
            entries.push(Value::Object(entry));
            lines.push(format!("{}  {}", safe_text(name), safe_text(id)));
        }
    }
    let mut out = io::stdout().lock();
    if json {
        writeln!(
            out,
            "{}",
            serde_json::to_string(&serde_json::json!({"models": entries}))?
        )?;
    } else if lines.is_empty() {
        writeln!(out, "No models found.")?;
    } else {
        for line in lines {
            writeln!(out, "{line}")?;
        }
    }
    Ok(())
}

async fn refresh(dir: &Path, filter: Option<&str>, json: bool) -> Result<()> {
    let registry = Registry::configured(dir)?;
    let targets: Vec<(&str, &Definition)> = match filter {
        Some(name) => {
            let def = registry
                .providers
                .get(name)
                .ok_or_else(|| anyhow!("unknown provider: {name}"))?;
            ensure!(
                def.fetch_models,
                "fetch_models is disabled for provider {name}"
            );
            vec![(name, def)]
        }
        None => registry
            .providers
            .iter()
            .filter(|(_, def)| def.fetch_models)
            .map(|(name, def)| (name.as_str(), def))
            .collect(),
    };
    let cache_path = dir.join("models-cache.json");
    let mut cache = match read_json(&cache_path)? {
        Some(Value::Object(map)) => map,
        Some(_) => bail!("invalid models-cache.json"),
        None => Map::new(),
    };
    let mut refreshed = Vec::new();
    for (name, def) in targets {
        let Catalog {
            models,
            reasoning_levels,
        } = fetch_models(dir, name, def).await?;
        let added = models
            .iter()
            .filter(|id| !def.model_metadata.contains_key(*id))
            .count();
        ensure!(
            def.model_metadata.len() + added <= MAX_CATALOG,
            "provider {name}: too many models"
        );
        cache.insert(
            name.to_owned(),
            serde_json::json!({
                "identity": def.identity(),
                "models": &models,
                "reasoning_levels": &reasoning_levels,
            }),
        );
        refreshed.push((name.to_owned(), models));
    }
    if !refreshed.is_empty() {
        write_json_atomic(&cache_path, &Value::Object(cache))?;
        if let Err(error) = rpc(
            &Profile {
                dir: dir.to_owned(),
            },
            Request::RefreshModels,
            false,
        )
        .await
        {
            bail!(
                "models-cache.json was updated on disk, but the xh service did not reload it: {error:#}. The running service kept its previous model catalog"
            );
        }
    }
    let mut out = io::stdout().lock();
    if json {
        let list: Vec<Value> = refreshed
            .iter()
            .map(|(name, models)| serde_json::json!({"provider": name, "models": models}))
            .collect();
        writeln!(
            out,
            "{}",
            serde_json::to_string(&serde_json::json!({"refreshed": list}))?
        )?;
    } else if refreshed.is_empty() {
        writeln!(out, "No providers with fetch_models enabled.")?;
    } else {
        for (name, models) in &refreshed {
            if models.is_empty() {
                writeln!(out, "{}  (no models)", safe_text(name))?;
            } else {
                let list = models
                    .iter()
                    .map(|model| safe_text(model))
                    .collect::<Vec<_>>()
                    .join(" ");
                writeln!(out, "{}  {list}", safe_text(name))?;
            }
        }
    }
    Ok(())
}

struct Catalog {
    models: Vec<String>,
    reasoning_levels: BTreeMap<String, Vec<String>>,
}

async fn fetch_models(dir: &Path, name: &str, def: &Definition) -> Result<Catalog> {
    let client = if super::is_loopback_http(&def.base_url) {
        super::http_client(false).or_else(|_| super::http_client(true))?
    } else {
        super::http_client(false)?
    };
    let url = format!("{}/models", def.base_url.trim_end_matches('/'));
    let headers = if let Some(auth_id) = def.auth_provider.as_deref() {
        let cred = crate::auth::AuthManager::ensure_fresh_credential(dir, &client, auth_id, None)
            .await?
            .with_context(|| format!("provider {name}: missing stored credentials"))?;
        let builtin_proto = match def.protocol {
            Protocol::Completion => crate::auth::BuiltinProtocol::OpenAiCompletion,
            Protocol::Responses => crate::auth::BuiltinProtocol::OpenAiResponses,
            Protocol::Anthropic => crate::auth::BuiltinProtocol::AnthropicMessages,
            Protocol::Gemini => crate::auth::BuiltinProtocol::GoogleGemini,
            Protocol::GoogleInteractions => crate::auth::BuiltinProtocol::GoogleInteractions,
        };
        crate::auth::build_request_headers_for_protocol(auth_id, &cred, None, Some(builtin_proto))?
    } else {
        def.headers()?
    };
    let mut response = client
        .get(&url)
        .headers(headers)
        .send()
        .await
        .map_err(|_| anyhow!("provider {name}: model list request failed"))?;
    let status = response.status();
    if !status.is_success() {
        bail!(
            "provider {name}: model list returned HTTP {}",
            status.as_u16()
        );
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        bail!("provider {name}: model list response is too large");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("provider {name}: cannot read model list"))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            bail!("provider {name}: model list response is too large");
        }
        body.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| anyhow!("provider {name}: invalid model list"))?;
    let items = match def.protocol {
        Protocol::Gemini | Protocol::GoogleInteractions => value
            .get("models")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("provider {name}: missing models list"))?,
        _ => value
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("provider {name}: missing data list"))?,
    };
    let mut models = BTreeSet::new();
    let mut levels = BTreeMap::new();
    for item in items {
        let id = match def.protocol {
            Protocol::Gemini | Protocol::GoogleInteractions => item
                .get("name")
                .and_then(Value::as_str)
                .map(|name| name.strip_prefix("models/").unwrap_or(name)),
            _ => item.get("id").and_then(Value::as_str),
        };
        let Some(id) = id else {
            continue;
        };
        if validate_model(def.protocol, id).is_err() {
            continue;
        }
        if def.only_configured_models && !def.model_metadata.contains_key(id) {
            continue;
        }
        if !models.contains(id) && models.len() >= MAX_MODELS {
            bail!("provider {name}: too many models (limit {MAX_MODELS})");
        }
        if !models.insert(id.to_owned()) {
            continue;
        }
        let found = parse_reasoning_levels(item, def.protocol);
        if !found.is_empty() {
            levels.insert(id.to_owned(), found);
        }
    }
    Ok(Catalog {
        models: models.into_iter().collect(),
        reasoning_levels: levels,
    })
}

fn parse_reasoning_levels(item: &Value, protocol: Protocol) -> Vec<String> {
    let mut levels = Vec::new();
    if !matches!(protocol, Protocol::Completion | Protocol::Responses) {
        return levels;
    }
    // An explicitly empty list means reasoning is disabled for this model.
    let (entries, nested) = match item.get("reasoning_levels") {
        Some(value) => (value, false),
        None => (&item["supported_reasoning_levels"], true),
    };
    let Some(entries) = entries.as_array() else {
        return levels;
    };
    for entry in entries {
        let value = if nested { &entry["effort"] } else { entry };
        if let Some(name) = value.as_str()
            && validate_effort(name).is_ok()
            && !levels.iter().any(|existing| existing == name)
        {
            levels.push(name.to_owned());
            if levels.len() == MAX_EFFORTS {
                break;
            }
        }
    }
    levels
}

fn protocol_name(protocol: Protocol) -> Result<String> {
    match serde_json::to_value(protocol)? {
        Value::String(name) => Ok(name),
        _ => bail!("invalid protocol"),
    }
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<()> {
    let dir = path.parent().context("invalid cache path")?;
    let tmp = dir.join(format!(".models-cache.{}.tmp", crate::new_id()));
    let data = serde_json::to_vec(value)?;
    ensure!(
        data.len() <= super::registry::MAX_CONFIG_BYTES,
        "model cache exceeds 4 MiB"
    );
    let mut file = fs::File::create_new(&tmp).context("cannot create model cache")?;
    let saved = file.write_all(&data).and_then(|()| fs::rename(&tmp, path));
    if saved.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    saved.context("cannot update models-cache.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reasoning_levels_keep_order_dedupe_and_reject_invalid() {
        let item = json!({
            "reasoning_levels": ["low", "bad level", "high", "low", 3, "x".repeat(33)],
            "supported_reasoning_levels": [{"effort": "medium"}],
        });
        assert_eq!(
            parse_reasoning_levels(&item, Protocol::Completion),
            ["low", "high"]
        );
    }

    #[test]
    fn empty_reasoning_levels_override_supported_fallback() {
        let item = json!({
            "reasoning_levels": [],
            "supported_reasoning_levels": [{"effort": "high"}],
        });
        assert!(parse_reasoning_levels(&item, Protocol::Responses).is_empty());
    }

    #[test]
    fn supported_reasoning_levels_supply_effort_fallback() {
        let item = json!({
            "supported_reasoning_levels": [
                {"effort": "low", "description": "ignored"},
                {"name": "ignored"},
                "unrecognized",
                {"effort": "medium"},
                {"effort": "low"},
                {"effort": "bad/level"},
            ],
        });
        assert_eq!(
            parse_reasoning_levels(&item, Protocol::Responses),
            ["low", "medium"]
        );
        assert_eq!(
            parse_reasoning_levels(&item, Protocol::Completion),
            ["low", "medium"]
        );
    }

    #[test]
    fn other_protocols_do_not_get_reasoning_levels() {
        let item = json!({"reasoning_levels": ["high"]});
        assert!(parse_reasoning_levels(&item, Protocol::Anthropic).is_empty());
        assert!(parse_reasoning_levels(&item, Protocol::Gemini).is_empty());
    }

    #[test]
    fn reasoning_levels_are_capped_at_max_efforts() {
        let names: Vec<String> = (0..40).map(|n| format!("l{n}")).collect();
        let item = json!({"reasoning_levels": names});
        let levels = parse_reasoning_levels(&item, Protocol::Completion);
        assert_eq!(levels.len(), MAX_EFFORTS);
        assert_eq!(levels[0], "l0");
        assert_eq!(levels[MAX_EFFORTS - 1], format!("l{}", MAX_EFFORTS - 1));
    }
}
