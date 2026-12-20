//! A profile selects one OpenAI-compatible endpoint. Only the daemon owns the
//! HTTP client. The persisted route and socket messages contain no credentials.
mod agent;
mod chat;
mod compact;
mod magpie;
pub(crate) use compact::{CompactOutput, CompactStream};
pub(crate) use magpie::{EFFORT as AGENT_EFFORT, MODEL as AGENT_MODEL};
pub(crate) mod sse;
mod wire;

use crate::protocol::{Choice, ImageData, Model, Route, ToolMode, ToolStep, Turn, Workspace};
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Url, header::HeaderValue};
use serde::Deserialize;
use std::{env, fs, io, path::Path, sync::Arc, time::Duration};
use tokio::{process::Command, sync::mpsc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    provider: Option<Source>,
    padding: Option<u16>,
    auto_compact: Option<bool>,
    thinking_display: Option<ThinkingDisplay>,
    theme: Option<crate::theme::Theme>,
    #[serde(default)]
    tools: ToolMode,
    #[serde(default)]
    mcp_servers: crate::tools::mcp::Servers,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Source {
    Fx(magpie::Reference),
    Direct(Config),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    base_url: String,
    model: String,
    api_key_env: Option<String>,
    reasoning_effort: Option<String>,
    context_window: Option<u64>,
}

impl Config {
    fn route(&self) -> Result<Route> {
        let base = self.base_url.trim_end_matches('/');
        ensure!(
            base.len() <= 2048 && !base.chars().any(char::is_whitespace),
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
        let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && local),
            "use HTTPS for providers outside localhost"
        );
        ensure!(
            !self.model.is_empty()
                && self.model.len() <= 256
                && !self
                    .model
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace()),
            "provider.model must be a model ID of 1 to 256 bytes"
        );
        if let Some(name) = &self.api_key_env {
            ensure!(
                !name.is_empty()
                    && name.len() <= 128
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && !name.as_bytes()[0].is_ascii_digit(),
                "provider.api_key_env must name an environment variable"
            );
        }
        if let Some(effort) = &self.reasoning_effort {
            ensure!(
                !effort.is_empty()
                    && effort.len() <= 32
                    && effort
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
                "invalid provider.reasoning_effort"
            );
        }
        Ok(Route {
            endpoint: format!("{}/chat/completions", url.as_str().trim_end_matches('/')),
            model: self.model.clone(),
        })
    }
}

fn settings(dir: &Path) -> Result<Option<Settings>> {
    let path = dir.join("settings.json");
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("cannot read xh settings.json"),
    };
    // Do not include a malformed field's contents in startup diagnostics.
    let settings: Settings = serde_json::from_slice(&data).map_err(|e| anyhow::anyhow!(
        "invalid settings.json at line {}, column {}. Check provider, tools and display settings. Theme colors use #RRGGBB.",e.line(),e.column()
    ))?;
    ensure!(
        settings.provider.is_some()
            || ((settings.padding.is_some()
                || settings.thinking_display.is_some()
                || settings.theme.is_some())
                && settings.tools == ToolMode::Off
                && settings.mcp_servers.is_empty()),
        "invalid settings.json, expected a provider"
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
        theme: settings.and_then(|s| s.theme).unwrap_or_default(),
    })
}

impl Source {
    fn config(self) -> Result<(Config, Vec<Model>)> {
        match self {
            Self::Fx(reference) => reference.load(),
            Self::Direct(config) => {
                let model = Model {
                    id: config.model.clone(),
                    efforts: config.reasoning_effort.iter().cloned().collect(),
                    context_window: config.context_window,
                };
                Ok((config, vec![model]))
            }
        }
    }
}

pub(crate) fn session_settings(dir: &Path) -> Result<(Option<Route>, ToolMode)> {
    let Some(settings) = settings(dir)? else {
        return Ok((None, ToolMode::Off));
    };
    let route = settings
        .provider
        .map(|provider| provider.config()?.0.route())
        .transpose()?;
    Ok((route, settings.tools))
}

pub(crate) fn mcp_servers(dir: &Path) -> Result<crate::tools::mcp::Servers> {
    Ok(settings(dir)?.map(|s| s.mcp_servers).unwrap_or_default())
}

pub(crate) fn expected_route(dir: &Path) -> Result<Option<Route>> {
    Ok(session_settings(dir)?.0)
}

// Never copy the shell environment wholesale or use a configured name as
// a process control variable. Freeze the URL and key together before spawn.
const CHILD_ROUTE: &str = "XH_SERVER_ROUTE";
const CHILD_KEY: &str = "XH_SERVER_CREDENTIAL";

#[derive(serde::Serialize, Deserialize)]
struct Connection {
    auto_compact: bool,
    route: Route,
    effort: Option<String>,
    models: Vec<Model>,
}

fn resolve(dir: &Path) -> Result<Option<(Connection, Option<String>)>> {
    let Some(settings) = settings(dir)? else {
        return Ok(None);
    };
    let Some(provider) = settings.provider else {
        return Ok(None);
    };
    let auto_compact = settings.auto_compact.unwrap_or(true);
    let (settings, models) = provider.config()?;
    let route = settings.route()?;
    let key = settings
        .api_key_env
        .map(|name| {
            let value = env::var(&name)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .with_context(|| format!("set {name} before starting xh"))?;
            ensure!(
                value.bytes().all(|b| b.is_ascii_graphic()),
                "invalid API key in {name}"
            );
            Ok::<_, anyhow::Error>(value)
        })
        .transpose()?;
    Ok(Some((
        Connection {
            auto_compact,
            route,
            effort: settings.reasoning_effort,
            models,
        },
        key,
    )))
}

pub(crate) fn configure_child(dir: &Path, cmd: &mut Command) -> Result<()> {
    if let Some((route, key)) = resolve(dir)? {
        cmd.env(CHILD_ROUTE, serde_json::to_string(&route)?);
        if let Some(key) = key {
            cmd.env(CHILD_KEY, key);
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Remote {
    auto_compact: bool,
    profile: std::path::PathBuf,
    client: Client,
    route: Route,
    auth: Option<HeaderValue>,
    effort: Option<String>,
    models: Vec<Model>,
}

pub(crate) struct TurnInput<'a> {
    pub turn: &'a Turn,
    pub images: Vec<ImageData>,
}

#[derive(Clone, Default)]
pub(crate) struct Provider(Option<Arc<Remote>>);

pub(crate) struct History<'a> {
    pub previous: &'a [Turn],
    pub summary: Option<&'a str>,
    pub details: &'a crate::detail::Details,
}

impl Provider {
    pub fn load(dir: &Path, detached: bool) -> Result<Self> {
        let config = if detached {
            env::var(CHILD_ROUTE)
                .ok()
                .map(|json| serde_json::from_str::<Connection>(&json))
                .transpose()?
                .map(|route| (route, env::var(CHILD_KEY).ok()))
        } else {
            resolve(dir)?
        };
        let Some((
            Connection {
                auto_compact,
                route,
                effort,
                models,
            },
            key,
        )) = config
        else {
            return Ok(Self::default());
        };
        let auth = key
            .map(|key| {
                let mut header =
                    HeaderValue::from_str(&format!("Bearer {key}")).context("invalid API key")?;
                header.set_sensitive(true);
                Ok::<_, anyhow::Error>(header)
            })
            .transpose()?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(600))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .context("failed to initialize model client")?;
        Ok(Self(Some(Arc::new(Remote {
            auto_compact,
            profile: dir.to_owned(),
            client,
            route,
            auth,
            models,
            effort,
        }))))
    }

    pub fn route(&self) -> Option<&Route> {
        self.0.as_ref().map(|p| &p.route)
    }

    pub fn auto_compact(&self) -> bool {
        self.0.as_ref().is_some_and(|r| r.auto_compact)
    }

    pub fn models(&self) -> &[Model] {
        self.0.as_ref().map_or(&[], |r| r.models.as_slice())
    }
    pub fn effort(&self) -> Option<&str> {
        self.0.as_ref()?.effort.as_deref()
    }
    pub fn validate_choice(&self, choice: &Choice) -> Result<()> {
        let model = self
            .models()
            .iter()
            .find(|m| m.id == choice.model)
            .context("Model unavailable in this profile")?;
        ensure!(
            match &choice.effort {
                Some(level) => model.efforts.contains(level),
                None => model.efforts.is_empty(),
            },
            "Unsupported thinking level for this model"
        );
        Ok(())
    }

    pub fn check(&self, expected: Option<&Route>) -> Result<()> {
        ensure!(
            self.route() == expected,
            "provider settings changed, run 'xh server stop' before using the new settings"
        );
        Ok(())
    }

    /// Snapshot the context at the start of execution, after the previous
    /// turn has committed and before any future queued prompts are eligible.
    pub fn start(
        &self,
        saved: Option<&Route>,
        workspace: Option<Workspace>,
        roster: crate::store::roster::Roster,
        history: History<'_>,
        current: TurnInput<'_>,
    ) -> Stream {
        let id = current.turn.id.clone();
        let (tx, rx) = mpsc::channel(8);
        let (wake, updates) = tokio::sync::watch::channel(false);
        let task = if saved != self.route() {
            tokio::spawn(async move {
                let _ = tx
                    .send(Output::Finished(Err(
                        "Session provider changed. Restore its settings or start a new session"
                            .into(),
                    )))
                    .await;
            })
        } else if let Some(remote) = self.0.clone() {
            let input = agent::messages(
                history.previous,
                current.turn,
                history.details,
                history.summary,
                &current.images,
            );
            let selected = current
                .turn
                .choice
                .as_ref()
                .map(|choice| {
                    self.validate_choice(choice)?;
                    let mut selected = (*remote).clone();
                    selected.route.model.clone_from(&choice.model);
                    selected.effort.clone_from(&choice.effort);
                    Ok::<_, anyhow::Error>(Arc::new(selected))
                })
                .transpose();
            tokio::spawn(async move {
                let result = match selected {
                    Ok(choice) => {
                        choice
                            .unwrap_or(remote)
                            .complete(input, workspace, roster, &tx, updates)
                            .await
                    }
                    Err(error) => Err(error.to_string()),
                };
                let _ = tx.send(Output::Finished(result)).await;
            })
        } else {
            let prompt = current.turn.prompt.clone();
            tokio::spawn(async move {
                simulate(&prompt, &tx).await;
                let _ = tx.send(Output::Finished(Ok(()))).await;
            })
        };
        Stream {
            id,
            rx,
            task,
            wake,
            pending: vec![],
        }
    }
}

type Handoff = Result<(Vec<crate::protocol::Guidance>, String), String>;
pub(crate) enum Output {
    TakeInput(tokio::sync::oneshot::Sender<Handoff>),
    Usage(Option<u64>),
    Detail(crate::detail::Kind, String, Option<crate::detail::Preview>),
    Text(String),
    Tool {
        step: ToolStep,
        committed: tokio::sync::oneshot::Sender<()>,
    },
    Finished(Result<(), String>),
}

pub(crate) struct Stream {
    wake: tokio::sync::watch::Sender<bool>,
    pub pending: Vec<String>,
    id: String,
    rx: mpsc::Receiver<Output>,
    task: tokio::task::JoinHandle<()>,
}

impl Stream {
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

async fn simulate(prompt: &str, tx: &mpsc::Sender<Output>) {
    let mut rest = prompt;
    let size = rest.len().div_ceil(12);
    let mut chunks = Vec::with_capacity(12);
    while !rest.is_empty() {
        let (head, tail) = rest.split_at(rest.ceil_char_boundary(size));
        chunks.push(head);
        rest = tail;
    }
    let step = Duration::from_millis(1200) / (chunks.len() as u32 + 1);
    for text in chunks {
        tokio::time::sleep(step).await;
        if tx.send(Output::Text(text.to_owned())).await.is_err() {
            break;
        }
    }
    tokio::time::sleep(step).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_allow_http_on_loopback_and_reject_secrets_in_urls() {
        let route = |url: &str| {
            Config {
                base_url: url.into(),
                model: "example".into(),
                api_key_env: None,
                reasoning_effort: None,
                context_window: None,
            }
            .route()
        };
        for url in [
            "http://localhost:8080/v1/",
            "http://[::1]/v1",
            "https://example.org/v1",
        ] {
            assert!(
                route(url)
                    .unwrap()
                    .endpoint
                    .ends_with("/v1/chat/completions")
            );
        }
        for url in [
            "https://name:secret@example.org",
            "https://example.org?a=secret",
            "http://example.org",
            "file:///etc",
            "http://localhost.example.org",
        ] {
            assert!(route(url).is_err());
        }
    }
    #[test]
    fn direct_provider_reads_optional_context_window() {
        for (settings, expected) in [
            (
                r#"{"provider":{"base_url":"https://example.org/v1","model":"example"}}"#,
                None,
            ),
            (
                r#"{"provider":{"base_url":"https://example.org/v1","model":"example","context_window":131072}}"#,
                Some(131072),
            ),
        ] {
            let settings: Settings = serde_json::from_str(settings).unwrap();
            let (config, models) = settings.provider.unwrap().config().unwrap();
            assert_eq!(config.context_window, expected);
            assert_eq!(models.len(), 1);
            assert_eq!(models[0].context_window, expected);
        }
    }
}
