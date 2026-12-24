//! A service owns one HTTP client. Sessions and workers pin a named destination.
mod agent;
mod anthropic;
mod compact;
mod completion;
mod gemini;
pub(crate) mod manage;
pub(crate) mod message;
mod registry;
mod responses;
pub(crate) mod sse;
mod stream;
mod transport;
mod worker;
pub(crate) use agent::{compact_call, ensure_not_compacted_placeholder, is_compacted_placeholder};
pub(crate) use compact::{CompactOutput, CompactStream};
pub(crate) use registry::Protocol;

use crate::protocol::{Choice, ImageData, Model, Route, ToolMode, ToolStep, Turn, Workspace};
use anyhow::{Context, Result, bail, ensure};
use registry::{Definition, Metadata, Registry};
use reqwest::{Client, header::HeaderMap};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read},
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
        settings.provider.is_some()
            || (settings.model.is_none()
                && settings.effort.is_none()
                && (settings.padding.is_some()
                    || settings.thinking_display.is_some()
                    || settings.theme.is_some()
                    || settings.theme_mode.is_some()
                    || settings.dark_theme.is_some()
                    || settings.light_theme.is_some()
                    || settings.theme_accent.is_some())
                && matches!(settings.mode, ToolMode::Read | ToolMode::Off)
                && settings.mcp_servers.is_empty()),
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

// The launching client freezes the normalized configured registry, cache
// snapshot and matching keys together. Only the private child pipe carries
// secrets, never a session, RPC, or command line.
#[derive(Serialize, Deserialize)]
struct Launch {
    registry: Registry,
    #[serde(default)]
    cache: Value,
    route: Route,
    effort: Option<String>,
    configured_model: Option<String>,
    configured_effort: Option<String>,
    subagent: worker::Subagent,
    auto_compact: bool,
    max_requests: Option<u32>,
    keys: BTreeMap<String, String>,
}

fn resolve(dir: &Path) -> Result<Option<Launch>> {
    let Some(settings) = settings(dir)?.filter(|s| s.provider.is_some()) else {
        return Ok(None);
    };
    let registry = Registry::configured(dir)?;
    let cache = Registry::cache(dir, &registry)?;
    let mut loaded = registry.clone();
    loaded.apply_cache(&cache)?;
    let route = settings.route(&loaded, None)?;
    let def = &loaded.providers[&route.provider];
    let choice = def.choose(&route.model, settings.effort.as_deref())?;
    let subagent = settings.subagent;
    let worker = subagent.provider.as_deref().unwrap_or(&route.provider);
    let worker_def = loaded
        .providers
        .get(worker)
        .context("unknown subagent.provider")?;
    let worker_model = subagent.model_for(&route, worker_def)?;
    worker_def.choose(worker_model, subagent.effort.as_deref())?;
    let mut keys = BTreeMap::new();
    for (name, provider) in &loaded.providers {
        if let Some(var) = &provider.api_key_env
            && let Ok(value) = env::var(var)
        {
            keys.insert(name.clone(), value);
        }
    }
    for name in [route.provider.as_str(), worker] {
        loaded.providers[name].headers_for(keys.get(name).map(String::as_str))?;
    }
    Ok(Some(Launch {
        registry,
        cache,
        route,
        effort: choice.effort,
        configured_model: settings.model,
        configured_effort: settings.effort,
        subagent,
        auto_compact: settings.auto_compact.unwrap_or(true),
        max_requests: settings.max_requests,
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
    configured_model: Option<String>,
    configured_effort: Option<String>,
    auto_compact: bool,
    max_requests: Option<u32>,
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
            protocol: self.connection().definition.protocol,
            model: self.route.model.clone(),
        }
    }
    fn select(&self, name: &str, choice: &Choice) -> Result<Self> {
        let conn = self.connections.get(name).context("unknown provider")?;
        ensure!(
            conn.headers.is_some(),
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
            registry,
            cache,
            route,
            effort,
            configured_model,
            configured_effort,
            subagent,
            auto_compact,
            max_requests,
            keys,
        }) = config
        else {
            return Ok(Self::default());
        };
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
        let without_system_ca = connections
            .values()
            .all(|connection| is_loopback_http(&connection.definition.base_url));
        Ok(Self(Some(Arc::new(Remote {
            snapshot,
            configured_model,
            configured_effort,
            auto_compact,
            max_requests,
            profile: dir.to_owned(),
            client: http_client(without_system_ca)?,
            route,
            effort,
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
        let mut registry = Registry::configured(dir)?;
        ensure!(*remote.snapshot == registry, "{changed}");
        ensure!(
            disk.provider.as_deref() == Some(remote.route.provider.as_str())
                && disk.model.as_deref() == remote.configured_model.as_deref()
                && disk.effort.as_deref() == remote.configured_effort.as_deref()
                && disk.auto_compact.unwrap_or(true) == remote.auto_compact
                && disk.max_requests == remote.max_requests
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
        let worker = remote
            .subagent
            .provider
            .as_deref()
            .unwrap_or(remote.route.provider.as_str());
        let worker_def = registry
            .providers
            .get(worker)
            .context("unknown subagent provider")?;
        let worker_model = remote.subagent.model_for(&remote.route, worker_def)?;
        worker_def
            .choose(worker_model, remote.subagent.effort.as_deref())
            .with_context(|| {
                format!(
                    "provider {worker}: subagent model {worker_model} is unavailable in the refreshed catalog; keeping the current provider"
                )
            })?;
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
        self.0
            .as_ref()
            .map(|r| r.connection().definition.models(&r.route.model))
            .unwrap_or_default()
    }
    pub fn names(&self) -> Vec<String> {
        self.0
            .as_ref()
            .map(|r| r.connections.keys().cloned().collect())
            .unwrap_or_default()
    }
    pub fn effort(&self) -> Option<&str> {
        self.0.as_ref()?.effort.as_deref()
    }
    pub fn resolve_choice(&self, choice: &Choice) -> Result<Choice> {
        self.0
            .as_ref()
            .context(CONFIGURE_MODEL)?
            .connection()
            .definition
            .choose(&choice.model, choice.effort.as_deref())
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
        let route = route.context(CONFIGURE_MODEL)?;
        let remote = self.0.as_ref().context(CONFIGURE_MODEL)?;
        let def = &remote
            .connections
            .get(&route.provider)
            .context("unknown provider")?
            .definition;
        let mut expected = def.route(&route.provider, None)?;
        expected.selected_from = Some(remote.route.provider.clone());
        ensure!(
            route.provider != remote.route.provider && expected == *route,
            "provider settings changed, run 'xh server stop' before using the new settings"
        );
        let choice = def.choose(&route.model, None)?;
        let mut selected = remote.select(&route.provider, &choice)?;
        selected.route = expected;
        Ok(Self(Some(Arc::new(selected))))
    }
    pub fn bound(&self, saved: Option<&Route>) -> Result<&Arc<Remote>> {
        let remote = self.0.as_ref().context(CONFIGURE_MODEL)?;
        ensure!(
            saved.context(
                "This session has no model. Use /new or 'xh new' to start a new session."
            )? == &remote.route,
            "session belongs to another provider, restore its settings or use 'xh new'"
        );
        Ok(remote)
    }
    pub fn target(&self, saved: Option<&Route>, choice: Option<&Choice>) -> Result<Arc<Remote>> {
        let remote = self.bound(saved)?;
        match choice {
            Some(choice) => Ok(Arc::new(remote.select(&remote.route.provider, choice)?)),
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
        let task = tokio::spawn(async move {
            let result = self
                .complete(
                    prompt,
                    target_agent,
                    input,
                    workspace,
                    current.shell,
                    roster,
                    progress,
                    updates,
                    direct_rx,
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
    Detail(crate::detail::Kind, String, Option<crate::detail::Preview>),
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
    pub async fn stop(active: &mut Option<Self>) {
        if let Some(mut stream) = active.take() {
            stream.task.abort();
            let _ = (&mut stream.task).await;
        }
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
        fs::write(dir.path().join("models.json"), r#"{"providers":{"lab":{"base_url":"https://example.org/v1","model_metadata":{"a/b":{"context_window":131072},"other":{}}}}}"#).unwrap();
        fs::write(dir.path().join("settings.json"),r#"{"provider":"lab","model":"a/b","subagent":{"model":"other","report":"every_turn","approval":"parent","quiet_seconds":0}}"#).unwrap();
        let config: Launch = serde_json::from_slice(&launch_config(dir.path()).unwrap()).unwrap();
        assert!(config.keys.is_empty());
        assert_eq!(config.route.model, "a/b");
        assert_eq!(
            config.registry.providers["lab"].models("a/b")[0].context_window,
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
            r#"{"model":"bad model"}"#,
            r#"{"effort":"bad effort"}"#,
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
}
