//! A service owns one HTTP client. Sessions and workers pin a named destination.
mod agent;
mod anthropic;
mod compact;
mod completion;
mod gemini;
mod interactions;
pub(crate) mod manage;
pub(crate) mod message;
mod registry;
mod responses;
pub(crate) mod retry;
pub(crate) mod sse;
mod stream;
mod transport;
mod worker;
pub(crate) use agent::{compact_call, ensure_not_compacted_placeholder, is_compacted_placeholder};
pub(crate) use compact::{CompactOutput, CompactStream};
pub(crate) use registry::Protocol;
pub(crate) use worker::ProjectSubagent;

use crate::protocol::{Choice, ImageData, Model, Route, ToolMode, ToolStep, Turn, Workspace};
use anyhow::{Context, Result, bail, ensure};
use registry::{Definition, Metadata, Registry};
use reqwest::{Client, header::HeaderMap};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, Read, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    provider: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    shell_path: Option<std::path::PathBuf>,
    // Accept the retired setting so existing profiles still load.
    #[serde(default, rename = "shell_sandbox")]
    _legacy_shell_sandbox: bool,
    #[serde(default)]
    subagent: worker::Subagent,
    padding: Option<u16>,
    auto_compact: Option<bool>,
    max_requests: Option<u32>,
    #[serde(default)]
    retry: retry::RetryPolicy,
    thinking_display: Option<ThinkingDisplay>,
    theme_mode: Option<crate::theme::Mode>,
    dark_theme: Option<crate::theme::Preset>,
    #[serde(alias = "light_name")]
    light_theme: Option<crate::theme::Preset>,
    theme_accent: Option<crate::theme::Accent>,
    theme: Option<crate::theme::ThemeInput>,
    #[serde(default, alias = "tools")]
    mode: ToolMode,
    #[serde(default)]
    mcp_servers: crate::tools::mcp::Servers,
}

fn settings(dir: &Path) -> Result<Option<Settings>> {
    let data = match fs::read(dir.join("settings.json")) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("cannot read xh settings.json"),
    };
    let settings: Settings = serde_json::from_slice(&data).map_err(|e| anyhow::anyhow!(
        "invalid settings.json at line {}, column {}. Use a provider name from models.json. Theme colors use #RRGGBB.",e.line(),e.column()
    ))?;
    ensure!(
        settings.provider.is_some() || (settings.model.is_none() && settings.effort.is_none()),
        "invalid settings.json, expected a provider"
    );
    ensure!(
        settings.max_requests != Some(0),
        "max_requests must be positive"
    );
    Ok(Some(settings))
}

pub(crate) const DEFAULT_PADDING: usize = 2;
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ThinkingDisplay {
    #[default]
    Collapsed,
    Expanded,
    Hidden,
}

pub(crate) struct DisplaySettings {
    pub padding: usize,
    pub thinking_display: ThinkingDisplay,
    pub theme: crate::theme::Theme,
}

pub(crate) fn display_settings(dir: &Path) -> Result<DisplaySettings> {
    let settings = settings(dir)?;
    Ok(DisplaySettings {
        padding: settings
            .as_ref()
            .and_then(|s| s.padding)
            .map_or(DEFAULT_PADDING, usize::from),
        thinking_display: settings
            .as_ref()
            .and_then(|s| s.thinking_display)
            .unwrap_or_default(),
        theme: settings
            .map(|s| {
                crate::theme::Theme::resolve(
                    s.theme_mode,
                    s.dark_theme,
                    s.light_theme,
                    s.theme_accent,
                    s.theme,
                )
            })
            .unwrap_or_default(),
    })
}

pub(crate) fn shell_path(dir: &Path) -> Result<Option<std::path::PathBuf>> {
    Ok(settings(dir)?.and_then(|s| s.shell_path))
}

pub(crate) fn mcp_servers(dir: &Path) -> Result<crate::tools::mcp::Servers> {
    Ok(settings(dir)?.map(|s| s.mcp_servers).unwrap_or_default())
}

pub(crate) const NO_MODEL: &str = "No model configured";
pub(crate) const CONFIGURE_MODEL: &str =
    "No model configured. Set provider in settings.json before sending a message.";

pub(crate) fn session_settings(dir: &Path) -> Result<(Option<Route>, ToolMode)> {
    let Some(settings) = settings(dir)?.filter(|s| s.provider.is_some()) else {
        return Ok((None, ToolMode::Off));
    };
    let registry = Registry::load(dir)?;
    Ok((Some(settings.route(&registry, None)?), settings.mode))
}

pub(crate) fn configured_route(dir: &Path) -> Result<Route> {
    session_settings(dir)?.0.context(CONFIGURE_MODEL)
}

pub(crate) fn named_route(dir: &Path, name: &str) -> Result<Route> {
    settings(dir)?
        .context(CONFIGURE_MODEL)?
        .route(&Registry::load(dir)?, Some(name))
}

pub(crate) fn models_json_provider_ids(dir: &Path) -> Result<BTreeSet<String>> {
    Ok(Registry::configured_models_json(dir)?
        .map(|reg| reg.providers.into_keys().collect())
        .unwrap_or_default())
}

fn write_settings_atomic(dir: &Path, map: &serde_json::Map<String, Value>) -> Result<()> {
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .recursive(true)
            .create(dir)
            .context("cannot create profile directory")?;
    }
    let path = dir.join("settings.json");
    let encoded = serde_json::to_vec_pretty(&Value::Object(map.clone()))?;
    let mut temp =
        tempfile::NamedTempFile::new_in(dir).context("cannot create temporary settings.json")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .context("cannot set permissions on settings.json")?;
    }
    temp.as_file_mut()
        .write_all(&encoded)
        .context("cannot write settings.json")?;
    temp.as_file()
        .sync_all()
        .context("cannot sync settings.json")?;
    temp.persist(&path)
        .map_err(|err| err.error)
        .context("cannot update settings.json")?;
    Ok(())
}

pub(crate) fn sync_settings_after_auth_change(
    dir: &Path,
    logged_in_provider: Option<&str>,
) -> Result<Option<String>> {
    let registry = Registry::configured_optional(dir, None)?;
    let path = dir.join("settings.json");
    let (existed, mut map) = match fs::read(&path) {
        Ok(data) => {
            let value: Value = serde_json::from_slice(&data).context("invalid settings.json")?;
            let obj = value
                .as_object()
                .cloned()
                .context("invalid settings.json")?;
            (true, obj)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => (false, serde_json::Map::new()),
        Err(err) => return Err(err).context("cannot read xh settings.json"),
    };
    let current_provider = map
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let current_valid = current_provider.as_deref().is_some_and(|p| {
        registry
            .as_ref()
            .is_some_and(|reg| reg.providers.contains_key(p))
    });
    match logged_in_provider {
        Some(new_id) => {
            if current_valid {
                return Ok(current_provider);
            }
            if registry
                .as_ref()
                .is_some_and(|reg| reg.providers.contains_key(new_id))
            {
                map.insert("provider".into(), Value::String(new_id.to_owned()));
                map.remove("model");
                map.remove("effort");
                if !existed && !map.contains_key("mode") {
                    map.insert("mode".into(), Value::String("read".into()));
                }
                write_settings_atomic(dir, &map)?;
                Ok(Some(new_id.to_owned()))
            } else {
                Ok(current_provider)
            }
        }
        None => {
            if current_valid {
                return Ok(current_provider);
            }
            if current_provider.is_none() {
                return Ok(None);
            }
            if let Some(next_id) = registry
                .as_ref()
                .and_then(|reg| reg.providers.keys().next().cloned())
            {
                map.insert("provider".into(), Value::String(next_id.clone()));
                map.remove("model");
                map.remove("effort");
                write_settings_atomic(dir, &map)?;
                Ok(Some(next_id))
            } else {
                map.remove("provider");
                map.remove("model");
                map.remove("effort");
                if map.is_empty() {
                    match fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err).context("cannot remove settings.json"),
                    }
                } else {
                    write_settings_atomic(dir, &map)?;
                }
                Ok(None)
            }
        }
    }
}

impl Settings {
    fn route(&self, registry: &Registry, name: Option<&str>) -> Result<Route> {
        let selected = self.provider.as_deref().context(CONFIGURE_MODEL)?;
        let name = name.unwrap_or(selected);
        let def = registry
            .providers
            .get(name)
            .context("unknown provider in models.json")?;
        let model = if name == selected {
            self.model.as_deref()
        } else {
            None
        };
        let mut route = def.route(name, model)?;
        route.selected_from = (name != selected).then(|| selected.into());
        Ok(route)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct LaunchAuthMeta {
    auth_provider: Option<String>,
    codex_mode: bool,
    claude_code_oauth: bool,
    #[serde(default)]
    model_protocols: BTreeMap<String, Protocol>,
    #[serde(default)]
    model_base_urls: BTreeMap<String, String>,
}

// The launching client freezes the normalized configured registry, cache
// snapshot and matching keys together. Only the private child pipe carries
// secrets, never a session, RPC, or command line.
#[derive(Serialize, Deserialize)]
struct Launch {
    registry: Registry,
    #[serde(default)]
    auth_meta: BTreeMap<String, LaunchAuthMeta>,
    #[serde(default)]
    cache: Value,
    route: Route,
    effort: Option<String>,
    configured_model: Option<String>,
    configured_effort: Option<String>,
    subagent: worker::Subagent,
    auto_compact: bool,
    max_requests: Option<u32>,
    #[serde(default)]
    retry: retry::RetryPolicy,
    keys: BTreeMap<String, String>,
}

fn extract_auth_meta(registry: &Registry) -> BTreeMap<String, LaunchAuthMeta> {
    let mut out = BTreeMap::new();
    for (id, def) in &registry.providers {
        let model_protocols: BTreeMap<String, Protocol> = def
            .model_metadata
            .iter()
            .filter_map(|(model, meta)| meta.protocol_override.map(|proto| (model.clone(), proto)))
            .collect();
        let model_base_urls: BTreeMap<String, String> = def
            .model_metadata
            .iter()
            .filter_map(|(model, meta)| {
                meta.base_url_override
                    .as_ref()
                    .map(|url| (model.clone(), url.clone()))
            })
            .collect();
        if def.auth_provider.is_some()
            || def.codex_mode
            || def.claude_code_oauth
            || !model_protocols.is_empty()
            || !model_base_urls.is_empty()
        {
            out.insert(
                id.clone(),
                LaunchAuthMeta {
                    auth_provider: def.auth_provider.clone(),
                    codex_mode: def.codex_mode,
                    claude_code_oauth: def.claude_code_oauth,
                    model_protocols,
                    model_base_urls,
                },
            );
        }
    }
    out
}

fn apply_auth_meta(registry: &mut Registry, auth_meta: &BTreeMap<String, LaunchAuthMeta>) {
    for (id, meta) in auth_meta {
        if let Some(def) = registry.providers.get_mut(id) {
            def.auth_provider = meta.auth_provider.clone();
            def.codex_mode = meta.codex_mode;
            def.claude_code_oauth = meta.claude_code_oauth;
            for (model, proto) in &meta.model_protocols {
                if let Some(model_meta) = def.model_metadata.get_mut(model) {
                    model_meta.protocol_override = Some(*proto);
                }
            }
            for (model, base_url) in &meta.model_base_urls {
                if let Some(model_meta) = def.model_metadata.get_mut(model) {
                    model_meta.base_url_override = Some(base_url.clone());
                }
            }
        }
    }
}

fn resolve(dir: &Path) -> Result<Option<Launch>> {
    let Some(settings) = settings(dir)?.filter(|s| s.provider.is_some()) else {
        return Ok(None);
    };
    let registry = Registry::configured(dir)?;
    let auth_meta = extract_auth_meta(&registry);
    let cache = Registry::cache(dir, &registry)?;
    let mut loaded = registry.clone();
    loaded.apply_cache(&cache)?;
    let route = settings.route(&loaded, None)?;
    let def = &loaded.providers[&route.provider];
    let choice = def.choose(&route.model, settings.effort.as_deref())?;
    let subagent = settings.subagent;
    let worker_choice = subagent.validate_for_registry(&loaded.providers)?;
    let mut keys = BTreeMap::new();
    for (name, provider) in &loaded.providers {
        if let Some(var) = &provider.api_key_env
            && let Ok(value) = env::var(var)
        {
            keys.insert(name.clone(), value);
        }
    }
    loaded.providers[route.provider.as_str()]
        .headers_for(keys.get(route.provider.as_str()).map(String::as_str))?;
    if let Some(worker) = worker_choice.as_ref().and_then(|c| c.provider.as_deref()) {
        loaded.providers[worker].headers_for(keys.get(worker).map(String::as_str))?;
    }
    Ok(Some(Launch {
        registry,
        auth_meta,
        cache,
        route,
        effort: choice.effort,
        configured_model: settings.model,
        configured_effort: settings.effort,
        subagent,
        auto_compact: settings.auto_compact.unwrap_or(true),
        max_requests: settings.max_requests,
        retry: settings.retry,
        keys,
    }))
}

fn check_models(dir: &Path) -> Result<()> {
    resolve(dir)?.context(CONFIGURE_MODEL)?;
    Ok(())
}

const MAX_LAUNCH: u64 = 16 * 1024 * 1024;
pub(crate) fn launch_config(dir: &Path) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&resolve(dir)?)?;
    ensure!(
        bytes.len() as u64 <= MAX_LAUNCH,
        "model configuration too large"
    );
    Ok(bytes)
}

fn is_loopback_http(base_url: &str) -> bool {
    registry::base_url(base_url).is_ok_and(|url| url.starts_with("http://"))
}

fn http_client(without_system_ca: bool) -> Result<Client> {
    let builder = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(90))
        .timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    let builder = if without_system_ca {
        // A loopback-only HTTP client can run on hosts without a CA bundle.
        // An empty trust store keeps any unexpected HTTPS connection closed.
        builder.tls_certs_only([])
    } else {
        builder
    };
    builder.build().context("failed to initialize model client")
}

struct Connection {
    definition: Definition,
    headers: Option<HeaderMap>,
}

#[derive(Clone)]
pub(crate) struct Remote {
    snapshot: Arc<Registry>,
    env_keys: Arc<BTreeMap<String, String>>,
    configured_model: Option<String>,
    configured_effort: Option<String>,
    auto_compact: bool,
    max_requests: Option<u32>,
    retry: retry::RetryPolicy,
    profile: std::path::PathBuf,
    client: Client,
    route: Route,
    effort: Option<String>,
    subagent: worker::Subagent,
    connections: Arc<BTreeMap<String, Connection>>,
}

impl Remote {
    fn connection(&self) -> &Connection {
        &self.connections[&self.route.provider]
    }
    fn metadata(&self) -> &Metadata {
        &self.connection().definition.model_metadata[&self.route.model]
    }
    pub(crate) fn supports_vision(&self) -> bool {
        self.metadata().supports_vision
    }
    pub(crate) fn producer(&self) -> crate::store::execution::Producer {
        crate::store::execution::Producer {
            provider: self.route.provider.clone(),
            protocol: self.connection().definition.protocol_for(&self.route.model),
            model: self.route.model.clone(),
        }
    }
    fn select(&self, name: &str, choice: &Choice) -> Result<Self> {
        let conn = self.connections.get(name).context("unknown provider")?;
        ensure!(
            conn.headers.is_some() || conn.definition.auth_provider.is_some(),
            "provider credentials unavailable, set the configured key and restart xh"
        );
        let selected = conn
            .definition
            .choose(&choice.model, choice.effort.as_deref())?;
        let route = conn.definition.route(name, Some(&selected.model))?;
        Ok(Self {
            route,
            effort: selected.effort,
            ..self.clone()
        })
    }
}

pub(crate) struct TurnInput<'a> {
    pub auto_compact: bool,
    pub shell: Option<Arc<crate::tools::shell::Shell>>,
    pub turn: &'a Turn,
    pub images: Vec<ImageData>,
}

#[derive(Clone, Default)]
pub(crate) struct Provider(Option<Arc<Remote>>);

pub(crate) struct History<'a> {
    pub previous: &'a [Turn],
    pub summary: Option<&'a str>,
    pub details: &'a crate::detail::Details,
    pub executions: &'a std::collections::HashMap<String, crate::store::execution::TurnExecution>,
}

impl Provider {
    pub fn load(dir: &Path, detached: bool) -> Result<Self> {
        let config = if detached {
            serde_json::from_reader(io::stdin().lock().take(MAX_LAUNCH + 1))
                .context("invalid private model configuration")?
        } else {
            resolve(dir)?
        };
        let Some(Launch {
            mut registry,
            auth_meta,
            cache,
            route,
            effort,
            configured_model,
            configured_effort,
            subagent,
            auto_compact,
            max_requests,
            retry,
            keys,
        }) = config
        else {
            return Ok(Self::default());
        };
        apply_auth_meta(&mut registry, &auth_meta);
        let snapshot = Arc::new(registry);
        let mut runtime = (*snapshot).clone();
        runtime.apply_cache(&cache)?;
        let connections: BTreeMap<_, _> = runtime
            .providers
            .into_iter()
            .map(|(id, definition)| {
                let headers = definition
                    .headers_for(keys.get(&id).map(String::as_str))
                    .ok();
                (
                    id,
                    Connection {
                        definition,
                        headers,
                    },
                )
            })
            .collect();
        let all_loopback = connections
            .values()
            .all(|connection| is_loopback_http(&connection.definition.base_url));
        let client = if all_loopback {
            http_client(false).or_else(|_| http_client(true))?
        } else {
            http_client(false)?
        };
        Ok(Self(Some(Arc::new(Remote {
            snapshot,
            env_keys: Arc::new(keys),
            configured_model,
            configured_effort,
            auto_compact,
            max_requests,
            retry,
            profile: dir.to_owned(),
            client,
            route,
            effort,
            subagent,
            connections: Arc::new(connections),
        }))))
    }

    pub fn reload_after_auth(&self, dir: &Path) -> Result<Self> {
        let mut keys = self
            .0
            .as_ref()
            .map(|remote| (*remote.env_keys).clone())
            .unwrap_or_default();
        let Some(settings) = settings(dir)?.filter(|s| s.provider.is_some()) else {
            return Ok(Self::default());
        };
        let Some(registry) = Registry::configured_optional(dir, Some(&keys))? else {
            return Ok(Self::default());
        };
        let cache = Registry::cache(dir, &registry)?;
        let mut loaded = registry.clone();
        loaded.apply_cache(&cache)?;
        for (name, def) in &loaded.providers {
            if !keys.contains_key(name)
                && let Some(var) = &def.api_key_env
                && let Ok(value) = env::var(var)
            {
                keys.insert(name.clone(), value);
            }
        }
        let route = settings.route(&loaded, None)?;
        let def = &loaded.providers[&route.provider];
        let choice = def.choose(&route.model, settings.effort.as_deref())?;
        let subagent = settings.subagent;
        let worker_choice = subagent.validate_for_registry(&loaded.providers)?;
        loaded.providers[route.provider.as_str()]
            .headers_for(keys.get(route.provider.as_str()).map(String::as_str))?;
        if let Some(worker) = worker_choice.as_ref().and_then(|c| c.provider.as_deref()) {
            loaded.providers[worker].headers_for(keys.get(worker).map(String::as_str))?;
        }
        let connections: BTreeMap<_, _> = loaded
            .providers
            .into_iter()
            .map(|(id, definition)| {
                let headers = definition
                    .headers_for(keys.get(&id).map(String::as_str))
                    .ok();
                (
                    id,
                    Connection {
                        definition,
                        headers,
                    },
                )
            })
            .collect();
        let all_loopback = connections
            .values()
            .all(|connection| is_loopback_http(&connection.definition.base_url));
        let client = if all_loopback {
            http_client(false).or_else(|_| http_client(true))?
        } else {
            http_client(false)?
        };
        Ok(Self(Some(Arc::new(Remote {
            snapshot: Arc::new(registry),
            env_keys: Arc::new(keys),
            configured_model: settings.model,
            configured_effort: settings.effort,
            auto_compact: settings.auto_compact.unwrap_or(true),
            max_requests: settings.max_requests,
            retry: settings.retry,
            profile: dir.to_owned(),
            client,
            route,
            effort: choice.effort,
            subagent,
            connections: Arc::new(connections),
        }))))
    }
    /// Rebuild the model catalog from models-cache.json while preserving the
    /// frozen connections, credentials, settings and role bindings. Returns a
    /// validated new provider atomically; running streams keep their snapshot.
    pub fn refresh_models(&self, dir: &Path) -> Result<Self> {
        let Some(remote) = self.0.as_ref() else {
            bail!(
                "xh service has no configured provider, run 'xh server stop' before refreshing models"
            );
        };
        let changed = "provider settings changed, run 'xh server stop' before refreshing models";
        let disk = settings(dir)?
            .filter(|settings| settings.provider.is_some())
            .context(changed)?;
        let mut registry = Registry::configured_with_keys(dir, Some(&remote.env_keys))?;
        ensure!(*remote.snapshot == registry, "{changed}");
        ensure!(
            disk.provider.as_deref() == Some(remote.route.provider.as_str())
                && disk.model.as_deref() == remote.configured_model.as_deref()
                && disk.effort.as_deref() == remote.configured_effort.as_deref()
                && disk.auto_compact.unwrap_or(true) == remote.auto_compact
                && disk.max_requests == remote.max_requests
                && disk.retry == remote.retry
                && disk.subagent == remote.subagent,
            "{changed}"
        );
        let cache = Registry::cache(dir, &registry)?;
        registry.apply_cache(&cache)?;
        let route_def = registry
            .providers
            .get(&remote.route.provider)
            .context(changed)?;
        ensure!(
            route_def.metadata(&remote.route.model).is_ok(),
            "provider {}: model {} is unavailable in the refreshed catalog; keeping the current provider",
            remote.route.provider,
            remote.route.model
        );
        route_def
            .choose(&remote.route.model, remote.effort.as_deref())
            .with_context(|| {
                format!(
                    "provider {}: model {} is unavailable with its current effort in the refreshed catalog; keeping the current provider",
                    remote.route.provider, remote.route.model
                )
            })?;
        let expected = disk.route(&registry, None).context(changed)?;
        ensure!(expected == remote.route, "{changed}");
        remote
            .subagent
            .validate_for_registry(&registry.providers)
            .context("configured subagent model is unavailable in the refreshed catalog; keeping the current provider")?;
        let mut connections = BTreeMap::new();
        for (id, definition) in registry.providers {
            let headers = remote
                .connections
                .get(&id)
                .context(changed)?
                .headers
                .clone();
            connections.insert(
                id,
                Connection {
                    definition,
                    headers,
                },
            );
        }
        Ok(Self(Some(Arc::new(Remote {
            connections: Arc::new(connections),
            ..remote.as_ref().clone()
        }))))
    }
    pub fn route(&self) -> Option<&Route> {
        self.0.as_ref().map(|r| &r.route)
    }
    pub fn auto_compact(&self) -> bool {
        self.0.as_ref().is_some_and(|r| r.auto_compact)
    }
    pub fn models(&self) -> Vec<Model> {
        let Some(remote) = self.0.as_ref() else {
            return Vec::new();
        };
        let mut models: Vec<Model> = remote
            .connections
            .iter()
            .filter(|(_, conn)| conn.headers.is_some() || conn.definition.auth_provider.is_some())
            .flat_map(|(provider, conn)| conn.definition.models(provider))
            .collect();
        models.sort_by(|a, b| {
            a.provider
                .to_ascii_lowercase()
                .cmp(&b.provider.to_ascii_lowercase())
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| a.id.to_ascii_lowercase().cmp(&b.id.to_ascii_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        models
    }
    pub fn names(&self) -> Vec<String> {
        self.0
            .as_ref()
            .map(|r| r.connections.keys().cloned().collect())
            .unwrap_or_default()
    }
    pub fn active_choice(&self, route: Option<&Route>, choice: Option<&Choice>) -> Option<Choice> {
        let target = self.target(route, choice).ok()?;
        Some(Choice {
            provider: Some(target.route.provider.clone()),
            model: target.route.model.clone(),
            effort: target.effort.clone(),
        })
    }
    pub fn resolve_choice(&self, choice: &Choice) -> Result<Choice> {
        let remote = self.0.as_ref().context(CONFIGURE_MODEL)?;
        let provider = choice
            .provider
            .as_deref()
            .unwrap_or(remote.route.provider.as_str());
        let conn = remote
            .connections
            .get(provider)
            .context("unknown provider")?;
        ensure!(
            conn.headers.is_some() || conn.definition.auth_provider.is_some(),
            "provider credentials unavailable, set the configured key and restart xh"
        );
        let mut resolved = conn
            .definition
            .choose(&choice.model, choice.effort.as_deref())?;
        resolved.provider = Some(provider.to_owned());
        Ok(resolved)
    }
    pub fn resolve_choice_any(&self, choice: &Choice) -> Result<Choice> {
        let remote = self.0.as_ref().context(CONFIGURE_MODEL)?;
        if choice.provider.is_some() {
            return self.resolve_choice(choice);
        }
        if let Ok(resolved) = self.resolve_choice(choice) {
            return Ok(resolved);
        }
        for (provider, conn) in remote.connections.iter() {
            if !(conn.headers.is_some() || conn.definition.auth_provider.is_some()) {
                continue;
            }
            if let Ok(mut resolved) = conn
                .definition
                .choose(&choice.model, choice.effort.as_deref())
            {
                resolved.provider = Some(provider.clone());
                return Ok(resolved);
            }
        }
        self.resolve_choice(choice)
    }
    pub fn check(&self, expected: Option<&Route>) -> Result<()> {
        ensure!(
            self.route() == expected,
            "provider settings changed, run 'xh server stop' before using the new settings"
        );
        Ok(())
    }
    pub fn for_route(&self, route: Option<&Route>) -> Result<Self> {
        if self.route() == route {
            return Ok(self.clone());
        }
        let Some(route) = route else {
            bail!("provider settings changed, run 'xh server stop' before using the new settings");
        };
        let Some(remote) = self.0.as_ref() else {
            bail!("provider settings changed, run 'xh server stop' before using the new settings");
        };
        ensure!(
            route.selected_from.is_some(),
            "provider settings changed, run 'xh server stop' before using the new settings"
        );
        let def = &remote
            .connections
            .get(&route.provider)
            .context("unknown provider")?
            .definition;
        ensure!(
            def.metadata(&route.model).is_ok() && def.endpoint(&route.model) == route.endpoint,
            "provider settings changed, run 'xh server stop' before using the new settings"
        );
        let choice = def.choose(&route.model, None)?;
        let mut selected = remote.select(&route.provider, &choice)?;
        selected.route = route.clone();
        Ok(Self(Some(Arc::new(selected))))
    }
    pub fn bound(&self, saved: Option<&Route>) -> Result<&Arc<Remote>> {
        let remote = self.0.as_ref().context(CONFIGURE_MODEL)?;
        ensure!(
            saved.context(
                "This session has no model. Select one with /model or start a session with 'xh new'."
            )? == &remote.route,
            "session belongs to another provider, restore its settings or select a model with /model"
        );
        Ok(remote)
    }
    pub fn target(&self, saved: Option<&Route>, choice: Option<&Choice>) -> Result<Arc<Remote>> {
        let remote = self.bound(saved)?;
        match choice {
            Some(choice) => {
                let name = choice
                    .provider
                    .as_deref()
                    .unwrap_or(remote.route.provider.as_str());
                Ok(Arc::new(remote.select(name, choice)?))
            }
            None => Ok(Arc::clone(remote)),
        }
    }
}

impl Remote {
    pub fn request_limit(&self, requested: Option<u32>) -> Option<u32> {
        self.max_requests.into_iter().chain(requested).min()
    }

    /// Snapshot the context at execution, after earlier turns have committed.
    pub fn start(
        self: Arc<Self>,
        workspace: Option<Workspace>,
        roster: crate::store::roster::Roster,
        history: History<'_>,
        current: TurnInput<'_>,
    ) -> Stream {
        let id = current.turn.id.clone();
        let prompt = current.turn.prompt.clone();
        let target_agent = current.turn.agent.clone();
        let producer = self.producer();
        let (tx, rx) = mpsc::channel(8);
        let (wake, updates) = tokio::sync::watch::channel(false);
        let input = agent::messages(
            history.previous,
            current.turn,
            history.details,
            history.summary,
            &current.images,
            &producer,
            history.executions,
        );
        let meter = crate::metrics::Meter::new(self.request_limit(current.turn.max_requests));
        let progress = agent::Progress::parent(tx.clone(), meter.clone());
        let (direct_tx, direct_rx) = mpsc::channel(32);
        let execution = Arc::new(std::sync::Mutex::new(
            crate::store::execution::LiveExecution::new(producer, prompt),
        ));
        let worker_execution = Arc::clone(&execution);
        let task = tokio::spawn(async move {
            let result = self
                .complete(
                    worker_execution,
                    target_agent,
                    input,
                    workspace,
                    current.shell,
                    roster,
                    progress,
                    updates,
                    direct_rx,
                    current.auto_compact,
                )
                .await;
            let _ = tx.send(Output::Finished(result)).await;
        });
        Stream {
            id,
            meter,
            rx,
            task,
            wake,
            pending: vec![],
            direct_tx,
            execution,
        }
    }
}

pub(crate) enum DirectOutcome {
    Delivered,
    TurnEnded,
}

pub(crate) struct DirectAgent {
    pub id: String,
    pub name: String,
    pub task: String,
    pub reply: tokio::sync::oneshot::Sender<Result<DirectOutcome, String>>,
}

#[derive(Clone, Debug)]
pub(crate) struct SteeredInput {
    pub guidance: crate::protocol::Guidance,
    pub images: Vec<ImageData>,
}

type Handoff = Result<(Vec<SteeredInput>, String), String>;
pub(crate) enum Output {
    TakeInput(tokio::sync::oneshot::Sender<Handoff>),
    Usage(Option<u64>),
    BeginRolling {
        before: u64,
        cancel: tokio::sync::oneshot::Sender<()>,
    },
    Compact(crate::protocol::CompactionState),
    Checkpoint {
        summary: String,
        covered_steps: usize,
        after_tokens: u64,
        committed: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    Detail(crate::detail::Kind, String, Option<crate::detail::Preview>),
    Retry(Option<crate::protocol::RetryState>),
    Text(String),
    Tool {
        step: ToolStep,
        committed: tokio::sync::oneshot::Sender<()>,
    },
    Finished(Result<crate::store::execution::TurnExecution, String>),
}

pub(crate) struct Stream {
    meter: crate::metrics::Meter,
    wake: tokio::sync::watch::Sender<bool>,
    pub pending: Vec<String>,
    id: String,
    rx: mpsc::Receiver<Output>,
    task: tokio::task::JoinHandle<()>,
    direct_tx: mpsc::Sender<DirectAgent>,
    execution: Arc<std::sync::Mutex<crate::store::execution::LiveExecution>>,
}

impl Stream {
    pub async fn direct_agent(
        &self,
        id: String,
        name: String,
        task: String,
    ) -> Result<DirectOutcome> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let message = DirectAgent {
            id,
            name,
            task,
            reply,
        };
        if self.direct_tx.send(message).await.is_err() {
            return Ok(DirectOutcome::TurnEnded);
        }
        match rx.await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(error)) => bail!("{error}"),
            Err(_) => Ok(DirectOutcome::TurnEnded),
        }
    }
    pub(crate) async fn checkpoint(
        &self,
        store: &crate::store::Store,
        session: &str,
        summary: String,
        covered_steps: usize,
        marker: &crate::protocol::CompactionMarker,
    ) -> Result<()> {
        let mut snapshot = self.execution.lock().unwrap().clone_completed();
        snapshot.set_checkpoint(summary.clone(), covered_steps)?;
        store
            .save_checkpoint(session, snapshot, marker.clone())
            .await?;
        self.execution
            .lock()
            .unwrap()
            .set_checkpoint(summary, covered_steps)
    }

    pub(crate) fn live_stats(&self) -> Box<crate::metrics::Stats> {
        Box::new(self.meter.snapshot())
    }
    pub(crate) fn stats(&self) -> Box<crate::metrics::Stats> {
        Box::new(self.meter.final_stats())
    }
    pub fn offer(&mut self, id: String) {
        self.pending.push(id);
        self.wake.send_replace(true);
    }
    pub fn forget(&mut self, id: &str) {
        self.pending.retain(|key| key != id);
        if self.pending.is_empty() {
            self.wake.send_replace(false);
        }
    }
    pub fn drain(&mut self) -> Vec<String> {
        self.wake.send_replace(false);
        std::mem::take(&mut self.pending)
    }
    pub(crate) fn snapshot_execution(
        &self,
        current_output: &str,
    ) -> crate::store::execution::TurnExecution {
        self.execution
            .lock()
            .unwrap()
            .snapshot_incomplete(current_output)
    }
    pub async fn stop(active: &mut Option<Self>) {
        if let Some(mut stream) = active.take() {
            stream.task.abort();
            let _ = (&mut stream.task).await;
        }
    }
    pub async fn stop_and_snapshot(
        active: &mut Option<Self>,
        current_output: &str,
    ) -> Option<crate::store::execution::TurnExecution> {
        let mut stream = active.take()?;
        stream.task.abort();
        let _ = (&mut stream.task).await;
        Some(stream.snapshot_execution(current_output))
    }
    pub async fn next(active: &mut Option<Self>) -> (String, Output) {
        let Some(stream) = active else {
            return std::future::pending().await;
        };
        let output = stream
            .rx
            .recv()
            .await
            .unwrap_or_else(|| Output::Finished(Err("Model worker stopped".into())));
        (stream.id.clone(), output)
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        // Cancel the HTTP read even when the upstream has stopped sending.
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use registry::base_url;
    #[test]
    fn loopback_http_detection_matches_allowed_local_plaintext() {
        for url in [
            "http://127.0.0.1:8080/v1",
            "http://localhost:8080/v1",
            "http://[::1]/v1",
        ] {
            assert!(is_loopback_http(url), "{url}");
        }
        for url in [
            "https://127.0.0.1:8080/v1",
            "https://localhost:8080/v1",
            "https://example.org/v1",
            "http://example.org/v1",
            "not a url",
        ] {
            assert!(!is_loopback_http(url), "{url}");
        }
    }

    #[test]
    fn loopback_only_client_builds_without_system_ca() {
        assert!(http_client(true).is_ok());
    }

    #[test]
    fn only_allow_http_on_loopback_and_reject_secrets_in_urls() {
        for url in [
            "http://localhost:8080/v1/",
            "http://[::1]/v1",
            "https://example.org/v1",
        ] {
            assert!(base_url(url).unwrap().ends_with("/v1"));
        }
        for url in [
            "https://name:secret@example.org",
            "https://example.org?a=secret",
            "http://example.org",
            "file:///etc",
            "http://localhost.example.org",
        ] {
            assert!(base_url(url).is_err());
        }
    }
    #[test]
    fn launch_freezes_models_without_reading_another_application() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("models.json"), r#"{"providers":{"lab":{"base_url":"https://example.org/v1","model_metadata":{"a/b":{"context_window":131072,"reasoning_efforts":{"high":{"reasoning_effort":"high"}}},"other":{}}}}}"#).unwrap();
        fs::write(dir.path().join("settings.json"),r#"{"provider":"lab","model":"a/b","subagent":{"provider":"lab","model":"other","report":"every_turn","approval":"parent","quiet_seconds":0}}"#).unwrap();
        let config: Launch = serde_json::from_slice(&launch_config(dir.path()).unwrap()).unwrap();
        assert!(config.keys.is_empty());
        assert_eq!(config.route.model, "a/b");
        assert_eq!(
            config.registry.providers["lab"].models("lab")[0].context_window,
            Some(131072)
        );
        assert_eq!(
            config.subagent.report,
            crate::protocol::ReportPolicy::EveryTurn
        );
        assert_eq!(
            config.subagent.approval,
            crate::protocol::ApprovalPolicy::Parent
        );
        assert_eq!(config.subagent.quiet_seconds, 0);
        for bad in [
            r#"{"provider":"lab"}"#,
            r#"{"model":"other"}"#,
            r#"{"effort":"high"}"#,
            r#"{"provider":"lab","model":"a/b"}"#,
            r#"{"provider":"lab","model":"other","effort":"high"}"#,
            r#"{"provider":"lab","model":"bad model"}"#,
            r#"{"provider":"lab","model":"a/b","effort":"bad effort"}"#,
            r#"{"report":"sometimes"}"#,
            r#"{"approval":"nobody"}"#,
            r#"{"quiet_seconds":-1}"#,
            r#"{"unknown":1}"#,
        ] {
            fs::write(
                dir.path().join("settings.json"),
                format!(r#"{{"provider":"lab","subagent":{bad}}}"#),
            )
            .unwrap();
            assert!(resolve(dir.path()).is_err(), "{bad}");
        }
    }

    #[test]
    fn display_settings_merges_top_level_and_nested_theme_options() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("settings.json"),
            r##"{"theme_mode":"dark","dark_theme":"catppuccin-macchiato","light_name":"catppuccin-latte","theme_accent":"mauve"}"##,
        )
        .unwrap();
        let display = display_settings(dir.path()).unwrap();
        let web = display.theme.web_theme();
        assert_eq!(web.mode, "dark");
        assert_eq!(web.dark_theme, "catppuccin-macchiato");
        assert_eq!(web.light_theme, "catppuccin-latte");
        assert_eq!(web.dark_accent, "#c6a0f6");
        assert_eq!(web.light_accent, "#8839ef");

        fs::write(
            dir.path().join("settings.json"),
            r##"{"theme":"catppuccin-frappe","light_theme":"catppuccin-latte"}"##,
        )
        .unwrap();
        let web = display_settings(dir.path()).unwrap().theme.web_theme();
        assert_eq!(web.mode, "auto");
        assert_eq!(web.dark_theme, "catppuccin-frappe");
        assert_eq!(web.light_theme, "catppuccin-latte");

        for bad in [
            r#"{"theme_mode":"neon"}"#,
            r#"{"dark_theme":"missing"}"#,
            r#"{"light_theme":"missing"}"#,
            r#"{"theme_accent":"invalid"}"#,
            r#"{"theme":"missing"}"#,
        ] {
            fs::write(dir.path().join("settings.json"), bad).unwrap();
            assert!(display_settings(dir.path()).is_err(), "{bad}");
        }
    }

    fn oauth_cred(access: &str) -> crate::auth::StoredCredential {
        crate::auth::StoredCredential::Oauth {
            access: access.into(),
            refresh: "ref-token".into(),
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
    fn merged_registry_loads_auth_only_and_coexists_with_models_json() {
        let dir = tempfile::tempdir().unwrap();
        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.insert("anthropic".into(), oauth_cred("ant-tok"));
            map.insert("openai-codex".into(), oauth_cred("codex-tok"));
            map.insert("google".into(), oauth_cred("goog-tok"));
            map.insert("github-copilot".into(), oauth_cred("gh-tok"));
            Ok(())
        })
        .unwrap();

        // Works with auth.json alone (no models.json).
        assert!(models_json_provider_ids(dir.path()).unwrap().is_empty());
        let reg = Registry::configured(dir.path()).unwrap();
        assert_eq!(
            reg.providers.keys().cloned().collect::<Vec<_>>(),
            vec!["anthropic", "github-copilot", "google", "openai-codex"]
        );

        let ant = &reg.providers["anthropic"];
        assert!(ant.claude_code_oauth);
        assert_eq!(ant.auth_provider.as_deref(), Some("anthropic"));
        assert_eq!(
            ant.endpoint("claude-sonnet-5-5"),
            "https://api.anthropic.com/v1/messages"
        );
        assert!(
            ant.model_metadata["claude-sonnet-5-5"]
                .effort_fields("high")
                .is_some()
        );
        assert!(ant.model_metadata["claude-haiku-4-5"].levels().is_empty());
        assert_eq!(ant.model_metadata["claude-haiku-4-5"].default_effort, None);
        assert!(ant.model_metadata["claude-opus-4-5"].levels().is_empty());
        assert_eq!(ant.model_metadata["claude-opus-4-5"].default_effort, None);

        let codex = &reg.providers["openai-codex"];
        assert!(codex.codex_mode);
        assert_eq!(
            codex.model_metadata["gpt-6.3-astra"].max_output_tokens,
            None
        );

        let google = &reg.providers["google"];
        assert_eq!(google.protocol, Protocol::GoogleInteractions);
        assert_eq!(
            google.endpoint("gemini-4-neon"),
            "https://generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota"
        );
        assert_eq!(
            google.model_metadata["gemini-4-neon"].effort_fields("high"),
            Some(&serde_json::json!({
                "generation_config": {
                    "thinking_level": "high",
                    "thinking_summaries": "auto",
                }
            }))
        );

        let copilot = &reg.providers["github-copilot"];
        assert_eq!(
            copilot.protocol_for("claude-sonnet-5.5"),
            Protocol::Anthropic
        );
        assert_eq!(
            copilot.endpoint("claude-sonnet-5.5"),
            "https://api.individual.githubcopilot.com/v1/messages"
        );
        assert_eq!(copilot.protocol_for("gpt-6.2-astra"), Protocol::Responses);
        assert_eq!(
            copilot.endpoint("gpt-6.2-astra"),
            "https://api.individual.githubcopilot.com/responses"
        );
        assert_eq!(copilot.protocol_for("gemini-4-neon"), Protocol::Completion);
        assert_eq!(
            copilot.endpoint("gemini-4-neon"),
            "https://api.individual.githubcopilot.com/chat/completions"
        );

        // Coexistence: models.json keeps custom definitions and gets auth_provider fallback when no api_key_env.
        fs::write(
            dir.path().join("models.json"),
            r#"{"providers":{"magpie":{"base_url":"https://magpie.example/v1","model_metadata":{"m1":{}}},"anthropic":{"protocol":"anthropic-messages","base_url":"https://custom-ant.example/v1","model_metadata":{"custom-claude":{}}}}}"#,
        )
        .unwrap();
        let ids = models_json_provider_ids(dir.path()).unwrap();
        assert_eq!(
            ids.into_iter().collect::<Vec<_>>(),
            vec!["anthropic", "magpie"]
        );
        let merged = Registry::configured(dir.path()).unwrap();
        assert_eq!(merged.providers["magpie"].auth_provider, None);
        assert_eq!(
            merged.providers["anthropic"].base_url,
            "https://custom-ant.example/v1"
        );
        assert_eq!(
            merged.providers["anthropic"].auth_provider.as_deref(),
            Some("anthropic")
        );
        assert!(merged.providers.contains_key("openai-codex"));

        // Detached Launch round-trip preserves internal auth_provider / codex_mode / protocol_override.
        fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"github-copilot","mode":"read"}"#,
        )
        .unwrap();
        let bytes = launch_config(dir.path()).unwrap();
        let mut launch: Launch = serde_json::from_slice(&bytes).unwrap();
        apply_auth_meta(&mut launch.registry, &launch.auth_meta);
        assert_eq!(
            launch.registry.providers["github-copilot"]
                .auth_provider
                .as_deref(),
            Some("github-copilot")
        );
        assert_eq!(
            launch.registry.providers["github-copilot"].protocol_for("gpt-6.2-astra"),
            Protocol::Responses
        );
        assert!(launch.registry.providers["openai-codex"].codex_mode);
    }

    #[test]
    fn sync_settings_after_auth_change_auto_activates_preserves_and_falls_back() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Empty profile: signing in activates provider and creates settings.json with mode=read.
        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.insert("openai-codex".into(), oauth_cred("tok-1"));
            Ok(())
        })
        .unwrap();
        let active = sync_settings_after_auth_change(dir.path(), Some("openai-codex")).unwrap();
        assert_eq!(active.as_deref(), Some("openai-codex"));
        let raw: Value =
            serde_json::from_slice(&fs::read(dir.path().join("settings.json")).unwrap()).unwrap();
        assert_eq!(raw["provider"], "openai-codex");
        assert_eq!(raw["mode"], "read");
        assert!(raw.get("model").is_none());

        // 2. Existing valid provider + user theme/mode: signing in to another provider preserves active default.
        fs::write(
            dir.path().join("models.json"),
            r#"{"providers":{"magpie":{"base_url":"https://magpie.example/v1","model_metadata":{"m1":{}}}}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"magpie","mode":"full","theme_mode":"dark"}"#,
        )
        .unwrap();
        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.insert("anthropic".into(), oauth_cred("tok-2"));
            Ok(())
        })
        .unwrap();
        let active = sync_settings_after_auth_change(dir.path(), Some("anthropic")).unwrap();
        assert_eq!(active.as_deref(), Some("magpie"));
        let raw: Value =
            serde_json::from_slice(&fs::read(dir.path().join("settings.json")).unwrap()).unwrap();
        assert_eq!(raw["provider"], "magpie");
        assert_eq!(raw["theme_mode"], "dark");
        assert_eq!(raw["mode"], "full");

        // 3. Logging out of active provider falls back to another remaining provider and clears model/effort.
        fs::remove_file(dir.path().join("models.json")).unwrap();
        fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"anthropic","model":"claude-sonnet-5-5","effort":"high","mode":"full","theme_mode":"dark"}"#,
        )
        .unwrap();
        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.remove("anthropic");
            Ok(())
        })
        .unwrap();
        let active = sync_settings_after_auth_change(dir.path(), None).unwrap();
        assert_eq!(active.as_deref(), Some("openai-codex"));
        let raw: Value =
            serde_json::from_slice(&fs::read(dir.path().join("settings.json")).unwrap()).unwrap();
        assert_eq!(raw["provider"], "openai-codex");
        assert!(raw.get("model").is_none());
        assert!(raw.get("effort").is_none());
        assert_eq!(raw["mode"], "full");
        assert_eq!(raw["theme_mode"], "dark");

        // 4. Logging out of the last provider while user settings remain keeps settings.json valid and unconfigured.
        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.remove("openai-codex");
            Ok(())
        })
        .unwrap();
        let active = sync_settings_after_auth_change(dir.path(), None).unwrap();
        assert_eq!(active, None);
        let raw: Value =
            serde_json::from_slice(&fs::read(dir.path().join("settings.json")).unwrap()).unwrap();
        assert!(raw.get("provider").is_none());
        assert_eq!(raw["mode"], "full");
        assert_eq!(raw["theme_mode"], "dark");
        assert_eq!(session_settings(dir.path()).unwrap(), (None, ToolMode::Off));

        // 5. Logging out of the last provider when settings.json only had provider removes settings.json.
        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.insert("openai-codex".into(), oauth_cred("tok-3"));
            Ok(())
        })
        .unwrap();
        fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"openai-codex"}"#,
        )
        .unwrap();
        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.remove("openai-codex");
            Ok(())
        })
        .unwrap();
        let active = sync_settings_after_auth_change(dir.path(), None).unwrap();
        assert_eq!(active, None);
        assert!(!dir.path().join("settings.json").exists());
    }

    #[test]
    fn reload_after_auth_updates_live_provider() {
        let dir = tempfile::tempdir().unwrap();
        let empty = Provider::load(dir.path(), false).unwrap();
        assert!(empty.route().is_none());
        assert!(empty.names().is_empty());

        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.insert("openai-codex".into(), oauth_cred("tok-1"));
            Ok(())
        })
        .unwrap();
        sync_settings_after_auth_change(dir.path(), Some("openai-codex")).unwrap();

        let loaded = empty.reload_after_auth(dir.path()).unwrap();
        assert_eq!(
            loaded.route().map(|r| r.provider.as_str()),
            Some("openai-codex")
        );
        assert_eq!(loaded.names(), vec!["openai-codex"]);

        crate::auth::AuthStore::mutate(dir.path(), |map| {
            map.remove("openai-codex");
            Ok(())
        })
        .unwrap();
        sync_settings_after_auth_change(dir.path(), None).unwrap();

        let cleared = loaded.reload_after_auth(dir.path()).unwrap();
        assert!(cleared.route().is_none());
        assert!(cleared.names().is_empty());
    }

    #[test]
    fn worker_resolution_enforces_strict_precedence_and_rejects_incomplete_without_fallback() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("models.json"),
            r#"{
              "providers": {
                "magpie": {
                  "protocol": "openai-completion",
                  "base_url": "http://127.0.0.1:9999/v1",
                  "default_model": "group/deepseek-flash",
                  "model_metadata": {
                    "group/deepseek-flash": {"reasoning_efforts": {"max": {}}},
                    "plain-model": {}
                  }
                },
                "google": {
                  "protocol": "openai-completion",
                  "base_url": "http://127.0.0.1:9998/v1",
                  "default_model": "gemini-2.5-pro",
                  "model_metadata": {
                    "gemini-2.5-pro": {"reasoning_efforts": {"high": {}, "medium": {}}}
                  }
                }
              }
            }"#,
        )
        .unwrap();

        // 1. No global or project subagent settings -> inherit main agent's active provider/model/effort
        //    (including after switching providers).
        fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"magpie","model":"group/deepseek-flash","effort":"max"}"#,
        )
        .unwrap();
        let Provider(Some(remote)) = Provider::load(dir.path(), false).unwrap() else {
            panic!("expected remote provider");
        };
        let switched = remote
            .select(
                "google",
                &Choice {
                    provider: Some("google".into()),
                    model: "gemini-2.5-pro".into(),
                    effort: Some("high".into()),
                },
            )
            .unwrap();
        let access = crate::tools::Access::default();
        let inherited = switched
            .worker_for_role(None, None, None, &access, None)
            .unwrap();
        assert_eq!(inherited.provider.as_deref(), Some("google"));
        assert_eq!(inherited.model, "gemini-2.5-pro");
        assert_eq!(inherited.effort.as_deref(), Some("high"));

        // 2. Explicit tool arguments must be complete; partial or invalid args error with no fallback.
        for (p, m, e, needle) in [
            (
                None,
                Some("gemini-2.5-pro"),
                Some("high"),
                "missing provider",
            ),
            (Some("google"), None, Some("high"), "missing model"),
            (None, None, Some("high"), "missing provider"),
            (
                Some("google"),
                Some("gemini-2.5-pro"),
                None,
                "effort is required",
            ),
            (
                Some("magpie"),
                Some("plain-model"),
                Some("high"),
                "does not support thinking levels",
            ),
            (
                Some("google"),
                Some("group/deepseek-flash"),
                Some("max"),
                "Model 'group/deepseek-flash' unavailable on provider 'google'",
            ),
            (
                Some("google"),
                Some("gemini-2.5-pro"),
                Some("max"),
                "Unsupported thinking level 'max'",
            ),
            (
                Some("missing"),
                Some("x"),
                Some("high"),
                "Unknown provider 'missing'",
            ),
        ] {
            let err = switched
                .worker_for_role(p, m, e, &access, None)
                .unwrap_err()
                .to_string();
            assert!(err.contains(needle), "expected '{needle}' in '{err}'");
        }

        // Complete tool args work, including cross-provider and level-less model without effort.
        let explicit = switched
            .worker_for_role(
                Some("magpie"),
                Some("group/deepseek-flash"),
                Some("max"),
                &access,
                None,
            )
            .unwrap();
        assert_eq!(explicit.provider.as_deref(), Some("magpie"));
        assert_eq!(explicit.model, "group/deepseek-flash");
        assert_eq!(explicit.effort.as_deref(), Some("max"));
        let worker_remote = switched.worker_remote(&explicit, None).unwrap();
        assert_eq!(worker_remote.route.provider, "magpie");
        assert_eq!(worker_remote.route.model, "group/deepseek-flash");

        let plain = switched
            .worker_for_role(Some("magpie"), Some("plain-model"), None, &access, None)
            .unwrap();
        assert_eq!(plain.provider.as_deref(), Some("magpie"));
        assert_eq!(plain.model, "plain-model");
        assert!(plain.effort.is_none());

        // 3. Global complete subagent settings take effect when omitted; project settings override global;
        //    incomplete project settings fail closed instead of falling back to global or main.
        fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"magpie","model":"group/deepseek-flash","effort":"max","subagent":{"provider":"magpie","model":"group/deepseek-flash","effort":"max"}}"#,
        )
        .unwrap();
        let Provider(Some(pinned)) = Provider::load(dir.path(), false).unwrap() else {
            panic!("expected remote provider");
        };
        let pinned_switched = pinned
            .select(
                "google",
                &Choice {
                    provider: Some("google".into()),
                    model: "gemini-2.5-pro".into(),
                    effort: Some("high".into()),
                },
            )
            .unwrap();
        let from_global = pinned_switched
            .worker_for_role(None, None, None, &access, None)
            .unwrap();
        assert_eq!(from_global.provider.as_deref(), Some("magpie"));
        assert_eq!(from_global.model, "group/deepseek-flash");
        assert_eq!(from_global.effort.as_deref(), Some("max"));

        // Project settings with only non-model fields still use global model.
        let project_report_only = ProjectSubagent {
            report: Some(crate::protocol::ReportPolicy::EveryTurn),
            ..Default::default()
        };
        let still_global = pinned_switched
            .worker_for_role(None, None, None, &access, Some(&project_report_only))
            .unwrap();
        assert_eq!(still_global.provider.as_deref(), Some("magpie"));
        assert_eq!(still_global.model, "group/deepseek-flash");

        // Project settings with complete model override global.
        let project_override = ProjectSubagent {
            provider: Some("google".into()),
            model: Some("gemini-2.5-pro".into()),
            effort: Some("medium".into()),
            ..Default::default()
        };
        let from_project = pinned_switched
            .worker_for_role(None, None, None, &access, Some(&project_override))
            .unwrap();
        assert_eq!(from_project.provider.as_deref(), Some("google"));
        assert_eq!(from_project.model, "gemini-2.5-pro");
        assert_eq!(from_project.effort.as_deref(), Some("medium"));

        // Incomplete project settings fail closed without falling back to global or main.
        let bad_project = ProjectSubagent {
            model: Some("gemini-2.5-pro".into()),
            effort: Some("medium".into()),
            ..Default::default()
        };
        let err = pinned_switched
            .worker_for_role(None, None, None, &access, Some(&bad_project))
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing provider"), "{err}");

        // Incomplete global settings fail at load/resolve with no fallback.
        fs::write(
            dir.path().join("settings.json"),
            r#"{"provider":"magpie","model":"group/deepseek-flash","subagent":{"model":"group/deepseek-flash","effort":"max"}}"#,
        )
        .unwrap();
        let Err(err) = Provider::load(dir.path(), false) else {
            panic!("expected incomplete global subagent settings to fail");
        };
        assert!(err.to_string().contains("missing provider"), "{err:#}");
    }

    async fn spawn_mock_http_server(
        responses: Vec<&'static [u8]>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_task = hits.clone();
        tokio::spawn(async move {
            for payload in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                hits_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut req_buf = [0u8; 4096];
                let _ = stream.read(&mut req_buf).await;
                if !payload.is_empty() {
                    let _ = stream.write_all(payload).await;
                    let _ = stream.flush().await;
                }
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{addr}/v1"), hits)
    }

    fn load_retry_remote(base_url: &str, retry_json: &str) -> Remote {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("models.json"),
            format!(
                r#"{{
                  "providers": {{
                    "lab": {{
                      "protocol": "openai-completion",
                      "base_url": "{base_url}",
                      "default_model": "lab-model",
                      "model_metadata": {{ "lab-model": {{}} }}
                    }}
                  }}
                }}"#
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("settings.json"),
            format!(r#"{{"provider":"lab","retry":{retry_json}}}"#),
        )
        .unwrap();
        match Provider::load(dir.path(), false).unwrap() {
            Provider(Some(remote)) => (*remote).clone(),
            _ => panic!("expected remote provider"),
        }
    }

    #[tokio::test]
    async fn transport_auto_retries_transient_http_and_connection_drops() {
        let ok_body = r#"{"choices":[{"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}]}"#;
        let ok_http: &'static [u8] = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                ok_body.len(),
                ok_body
            )
            .into_bytes()
            .into_boxed_slice(),
        );
        let err_503: &'static [u8] =
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy";
        let err_429: &'static [u8] =
            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow";
        // Attempt 1: abrupt TCP drop (empty payload), Attempt 2: 503, Attempt 3: 429, Attempt 4: 200 OK
        let (base_url, hits) = spawn_mock_http_server(vec![b"", err_503, err_429, ok_http]).await;
        let remote = load_retry_remote(&base_url, r#"{"max_retries":3,"base_delay_ms":0}"#);
        let (tx, mut rx) = mpsc::channel(32);
        let mut budget = 16 * 1024;
        let messages = [message::Message::user("hi")];
        let reply = remote
            .request(
                &messages,
                &[],
                transport::Destination::Parent(&tx),
                &mut budget,
                None,
            )
            .await
            .expect("expected request to recover after transient failures");
        assert!(matches!(
            reply.assistant,
            message::Message::Assistant { ref text, .. } if text == "recovered"
        ));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 4);

        drop(tx);
        let mut retry_events = Vec::new();
        while let Some(out) = rx.recv().await {
            if let Output::Retry(state) = out {
                retry_events.push(state);
            }
        }
        // Expect 3 retry notices followed by a final clear (None) when attempt 4 gets 200 OK.
        assert_eq!(retry_events.len(), 4);
        assert_eq!(retry_events[0].as_ref().map(|r| r.attempt), Some(1));
        assert_eq!(retry_events[1].as_ref().map(|r| r.attempt), Some(2));
        assert_eq!(retry_events[2].as_ref().map(|r| r.attempt), Some(3));
        assert!(retry_events[3].is_none());
    }

    #[tokio::test]
    async fn transport_does_not_retry_quota_exhaustion_429() {
        let body = r#"{"error":{"type":"insufficient_quota","message":"quota exhausted"}}"#;
        let err_429: &'static [u8] = Box::leak(
            format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .into_bytes()
            .into_boxed_slice(),
        );
        let (base_url, hits) = spawn_mock_http_server(vec![err_429, err_429]).await;
        let remote = load_retry_remote(&base_url, r#"{"max_retries":3,"base_delay_ms":0}"#);
        let mut budget = 16 * 1024;
        let messages = [message::Message::user("hi")];
        let Err(err) = remote
            .request(
                &messages,
                &[],
                transport::Destination::Silent,
                &mut budget,
                None,
            )
            .await
        else {
            panic!("expected quota exhaustion error");
        };
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(err, "Model HTTP 429 · rate limit or quota exceeded");
    }

    #[tokio::test]
    async fn transport_does_not_retry_after_partial_stream_output() {
        // Chunked SSE response that emits visible text then drops TCP connection abruptly
        // without terminating chunk (triggers mid-stream read error).
        let partial_sse: &'static [u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n57\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"hello \"},\"finish_reason\":null}]}\n\n\r\n";
        let (base_url, hits) = spawn_mock_http_server(vec![partial_sse, partial_sse]).await;
        let remote = load_retry_remote(&base_url, r#"{"max_retries":3,"base_delay_ms":0}"#);
        let (tx, mut rx) = mpsc::channel(32);
        let mut budget = 16 * 1024;
        let messages = [message::Message::user("hi")];
        let Err(err) = remote
            .request(
                &messages,
                &[],
                transport::Destination::Parent(&tx),
                &mut budget,
                None,
            )
            .await
        else {
            panic!("expected stream interruption error");
        };
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(err.contains("interrupted"), "{err}");
        let mut texts = Vec::new();
        drop(tx);
        while let Some(out) = rx.recv().await {
            if let Output::Text(text) = out {
                texts.push(text);
            }
        }
        assert_eq!(texts, vec!["hello "]);
    }
}
