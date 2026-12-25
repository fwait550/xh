//! Interactive OAuth flow state machine, token refresh, and logout/revocation manager.
use crate::auth::{
    callback::{CallbackOptions, CallbackPayload, CallbackServer},
    catalog::{
        ANTHROPIC_CALLBACK_PORT, ANTHROPIC_CLIENT_ID, ANTHROPIC_COPY_CODE_REDIRECT_URI,
        ANTHROPIC_SCOPES, CODEX_CALLBACK_PORT, CODEX_CLIENT_ID, CODEX_DEVICE_REDIRECT_URI,
        CODEX_REDIRECT_URI, CODEX_SCOPE, COPILOT_API_VERSION, COPILOT_CLIENT_ID,
        COPILOT_EDITOR_VERSION, COPILOT_INTEGRATION_ID, COPILOT_PLUGIN_VERSION, COPILOT_USER_AGENT,
        GOOGLE_QUOTA_SCOPE, GOOGLE_SCOPES, KIMI_CLIENT_ID, META_CLIENT_ID, OAuthEndpoints,
        OPENAI_CALLBACK_PORT, OPENAI_DIRECT_SCOPE, OPENAI_DYNAMIC_CLIENT_ID, OPENAI_REDIRECT_URI,
        OPENAI_RESOURCE, OPENAI_SCOPE, PROVIDERS, ProviderSpec, VERCEL_CLIENT_ID, VERCEL_SCOPE,
        XAI_CLIENT_ID, XAI_SCOPE, copilot_base_url_from_token, custom_provider_info,
        google_client_id, google_client_secret, google_client_secret_for, method_infos,
        parse_enterprise_domain, provider_info, resolve_provider,
    },
    dpop::{DpopKeyPair, parse_http_date_unix},
    models::{normalize_azure_endpoint, parse_copilot_models_response, validate_cloudflare_id},
    pkce::{
        PkcePair, decode_jwt_payload, extract_jwt_email, extract_jwt_sub,
        extract_openai_account_id, form_encode, parse_authorization_input, random_base64url,
        random_hex, sha256_base64url, trusted_auth_url,
    },
    store::{AuthStore, StoredCredential},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Client,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, USER_AGENT},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, Notify, oneshot, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};
use uuid::Uuid;
use xh_protocol::auth::{AuthFlowPhase, AuthFlowView, AuthReply};

const FLOW_TTL: Duration = Duration::from_secs(15 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const OAUTH_RETRY_DELAYS_MS: [u64; 3] = [250, 600, 1200];
const REFRESH_MARGIN_MS: i64 = 5 * 60 * 1000;
const META_KEY_LIFETIME_MS: i64 = 24 * 60 * 60 * 1000;
const DEFAULT_TOKEN_TTL_SECS: i64 = 3600;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    now_ms() / 1000
}

type RefreshLockMap = HashMap<(PathBuf, String), Arc<Mutex<()>>>;
type SyncLockMap = HashMap<String, (Instant, Arc<Mutex<bool>>)>;

fn refresh_lock_for(profile_dir: &Path, provider_id: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<RefreshLockMap>> = OnceLock::new();
    let table = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = table.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry((profile_dir.to_path_buf(), provider_id.to_owned()))
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

pub(crate) struct AuthManager {
    profile_dir: PathBuf,
    client: Client,
    flows: Mutex<HashMap<String, ManagedFlow>>,
    sync_locks: Mutex<SyncLockMap>,
    #[cfg(test)]
    test_base_override: Option<String>,
}

struct ManagedFlow {
    created_at: Instant,
    view: Arc<Mutex<AuthFlowView>>,
    done_notify: Arc<Notify>,
    action: FlowAction,
}

#[derive(Clone, Copy)]
enum ApiKeyStep {
    Secret,
    AzureEndpoint,
    CloudflareAccountId,
    CloudflareGatewayId,
}

enum FlowAction {
    ChooseMethod {
        provider_id: String,
        domain: Option<String>,
        only_account: bool,
    },
    ApiKey {
        provider_id: String,
        step: ApiKeyStep,
        key: Option<String>,
        env: BTreeMap<String, String>,
        domain: Option<String>,
    },
    EnterpriseDomain,
    CopyCodeAnthropic {
        verifier: String,
    },
    Background {
        manual_tx: Option<oneshot::Sender<String>>,
        cancel_tx: watch::Sender<bool>,
        task: JoinHandle<()>,
    },
    Done,
}

impl ManagedFlow {
    fn abort(&mut self) {
        if let FlowAction::Background {
            cancel_tx, task, ..
        } = &mut self.action
        {
            let _ = cancel_tx.send(true);
            task.abort();
        }
        self.action = FlowAction::Done;
    }
}

impl AuthManager {
    pub(crate) fn new(profile_dir: PathBuf) -> Self {
        let loopback_only = crate::auth::pkce::test_oauth_base_url()
            .ok()
            .flatten()
            .is_some();
        let client = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(HTTP_TIMEOUT)
            .build()
            .or_else(|err| {
                if loopback_only {
                    Client::builder()
                        .connect_timeout(CONNECT_TIMEOUT)
                        .timeout(HTTP_TIMEOUT)
                        .tls_certs_only([])
                        .build()
                } else {
                    Err(err)
                }
            })
            .unwrap_or_else(|_| Client::new());
        Self::with_client(profile_dir, client)
    }

    pub(crate) fn with_client(profile_dir: PathBuf, client: Client) -> Self {
        Self {
            profile_dir,
            client,
            flows: Mutex::new(HashMap::new()),
            sync_locks: Mutex::new(HashMap::new()),
            #[cfg(test)]
            test_base_override: None,
        }
    }

    #[cfg(test)]
    fn with_test_base(profile_dir: PathBuf, test_base: String) -> Self {
        Self {
            profile_dir,
            client: Client::new(),
            flows: Mutex::new(HashMap::new()),
            sync_locks: Mutex::new(HashMap::new()),
            test_base_override: Some(test_base),
        }
    }

    pub(crate) async fn sync_lock(&self, flow_id: &str) -> Arc<Mutex<bool>> {
        let now = Instant::now();
        let mut guard = self.sync_locks.lock().await;
        guard.retain(|_, (created, _)| now.duration_since(*created) < FLOW_TTL);
        guard
            .entry(flow_id.to_owned())
            .or_insert_with(|| (now, Arc::new(Mutex::new(false))))
            .1
            .clone()
    }

    fn load_endpoints(&self) -> Result<OAuthEndpoints> {
        #[cfg(test)]
        if let Some(base) = &self.test_base_override {
            return Ok(OAuthEndpoints {
                test_base: Some(base.clone()),
            });
        }
        OAuthEndpoints::load()
    }

    pub(crate) async fn usage(
        &self,
        provider: Option<&str>,
    ) -> Result<xh_protocol::usage::UsageReport> {
        super::usage::fetch_usage(&self.profile_dir, &self.client, provider).await
    }

    pub(crate) fn status(
        &self,
        active_provider: Option<String>,
        available_providers: Vec<String>,
        configured_in_models_json: &BTreeSet<String>,
    ) -> Result<AuthReply> {
        let creds = AuthStore::read(&self.profile_dir)?;
        let known: BTreeSet<&str> = PROVIDERS.iter().map(|spec| spec.id).collect();
        let mut providers: Vec<_> = PROVIDERS
            .iter()
            .map(|spec| {
                provider_info(
                    spec,
                    creds.get(spec.id),
                    configured_in_models_json.contains(spec.id),
                )
            })
            .collect();
        // Only built-in providers appear in /login. Custom models.json gateways
        // (such as aggregators like magpie) are not login providers; orphaned
        // non-builtin credentials already saved in auth.json are included with
        // no login methods solely so /logout can still remove them.
        let extras: BTreeSet<String> = creds
            .keys()
            .filter(|id| !known.contains(id.as_str()))
            .cloned()
            .collect();
        for id in extras {
            providers.push(custom_provider_info(
                &id,
                creds.get(&id),
                configured_in_models_json.contains(&id),
            ));
        }
        providers.sort_by(|a, b| {
            a.id.to_ascii_lowercase()
                .cmp(&b.id.to_ascii_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(AuthReply::Status {
            active_provider,
            available_providers,
            providers,
        })
    }

    async fn prune_expired_locked(flows: &mut HashMap<String, ManagedFlow>) {
        let now = Instant::now();
        let expired_ids: Vec<String> = flows
            .iter()
            .filter(|(_, flow)| now.duration_since(flow.created_at) >= FLOW_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_ids {
            if let Some(mut flow) = flows.remove(&id) {
                flow.abort();
            }
        }
    }

    pub(crate) async fn start(
        &self,
        provider: &str,
        method: Option<&str>,
        domain: Option<&str>,
    ) -> Result<AuthFlowView> {
        let flow_id = format!("auth-{}", random_hex(12)?);

        let managed = if let Some(spec) = resolve_provider(provider) {
            match method {
                None => {
                    let methods = method_infos(spec);
                    let view = AuthFlowView {
                        flow_id: flow_id.clone(),
                        provider: spec.id.to_owned(),
                        provider_name: spec.name.to_owned(),
                        method: String::new(),
                        phase: AuthFlowPhase::ChooseMethod,
                        methods,
                        auth_url: None,
                        user_code: None,
                        instructions: Some(format!("Choose how to sign in to {}:", spec.name)),
                        prompt_label: Some("Method".into()),
                        prompt_placeholder: None,
                        secret_input: false,
                        error: None,
                        account: None,
                        active_provider: None,
                        available_providers: vec![],
                    };
                    ManagedFlow {
                        created_at: Instant::now(),
                        view: Arc::new(Mutex::new(view)),
                        done_notify: Arc::new(Notify::new()),
                        action: FlowAction::ChooseMethod {
                            provider_id: spec.id.to_owned(),
                            domain: domain.map(str::to_owned),
                            only_account: false,
                        },
                    }
                }
                Some(m) if m.eq_ignore_ascii_case("account") || m.eq_ignore_ascii_case("oauth") => {
                    let methods: Vec<_> = method_infos(spec)
                        .into_iter()
                        .filter(|info| info.kind != "api_key")
                        .collect();
                    ensure!(
                        !methods.is_empty(),
                        "{} does not support account sign-in",
                        spec.name
                    );
                    if methods.len() == 1 && methods[0].available {
                        self.begin_method(&flow_id, spec, &methods[0].id, domain)
                            .await?
                    } else {
                        let view = AuthFlowView {
                            flow_id: flow_id.clone(),
                            provider: spec.id.to_owned(),
                            provider_name: spec.name.to_owned(),
                            method: String::new(),
                            phase: AuthFlowPhase::ChooseMethod,
                            methods,
                            auth_url: None,
                            user_code: None,
                            instructions: Some(format!("Choose how to sign in to {}:", spec.name)),
                            prompt_label: Some("Method".into()),
                            prompt_placeholder: None,
                            secret_input: false,
                            error: None,
                            account: None,
                            active_provider: None,
                            available_providers: vec![],
                        };
                        ManagedFlow {
                            created_at: Instant::now(),
                            view: Arc::new(Mutex::new(view)),
                            done_notify: Arc::new(Notify::new()),
                            action: FlowAction::ChooseMethod {
                                provider_id: spec.id.to_owned(),
                                domain: domain.map(str::to_owned),
                                only_account: true,
                            },
                        }
                    }
                }
                Some(method_id) => self.begin_method(&flow_id, spec, method_id, domain).await?,
            }
        } else {
            bail!("unknown auth provider: {provider}");
        };

        let snapshot = managed.view.lock().await.clone();
        let mut guard = self.flows.lock().await;
        Self::prune_expired_locked(&mut guard).await;
        guard.insert(flow_id, managed);
        Ok(snapshot)
    }

    pub(crate) async fn poll(&self, flow_id: &str) -> Result<AuthFlowView> {
        let view_arc = {
            let mut guard = self.flows.lock().await;
            Self::prune_expired_locked(&mut guard).await;
            guard
                .get(flow_id)
                .map(|f| f.view.clone())
                .with_context(|| format!("unknown or expired auth flow: {flow_id}"))?
        };
        let snapshot = view_arc.lock().await.clone();
        Ok(snapshot)
    }

    pub(crate) async fn input(&self, flow_id: &str, input: &str) -> Result<AuthFlowView> {
        enum Dispatch {
            ChooseMethod {
                provider_id: String,
                domain: Option<String>,
                only_account: bool,
            },
            ApiKey {
                provider_id: String,
                step: ApiKeyStep,
                key: Option<String>,
                env: BTreeMap<String, String>,
                domain: Option<String>,
                view: Arc<Mutex<AuthFlowView>>,
            },
            EnterpriseDomain,
            CopyCodeAnthropic {
                verifier: String,
                view: Arc<Mutex<AuthFlowView>>,
            },
            BackgroundManual {
                view: Arc<Mutex<AuthFlowView>>,
                done_notify: Arc<Notify>,
            },
        }

        let dispatch = {
            let mut guard = self.flows.lock().await;
            Self::prune_expired_locked(&mut guard).await;
            let flow = guard
                .get_mut(flow_id)
                .with_context(|| format!("unknown or expired auth flow: {flow_id}"))?;
            match &mut flow.action {
                FlowAction::ChooseMethod {
                    provider_id,
                    domain,
                    only_account,
                } => Dispatch::ChooseMethod {
                    provider_id: provider_id.clone(),
                    domain: domain.clone(),
                    only_account: *only_account,
                },
                FlowAction::ApiKey {
                    provider_id,
                    step,
                    key,
                    env,
                    domain,
                } => Dispatch::ApiKey {
                    provider_id: provider_id.clone(),
                    step: *step,
                    key: key.clone(),
                    env: env.clone(),
                    domain: domain.clone(),
                    view: flow.view.clone(),
                },
                FlowAction::EnterpriseDomain => Dispatch::EnterpriseDomain,
                FlowAction::CopyCodeAnthropic { verifier } => Dispatch::CopyCodeAnthropic {
                    verifier: verifier.clone(),
                    view: flow.view.clone(),
                },
                FlowAction::Background { manual_tx, .. } => {
                    let tx = manual_tx
                        .take()
                        .context("this auth flow is not awaiting manual input")?;
                    let _ = tx.send(input.to_owned());
                    Dispatch::BackgroundManual {
                        view: flow.view.clone(),
                        done_notify: flow.done_notify.clone(),
                    }
                }
                FlowAction::Done => bail!("auth flow {flow_id} has already finished"),
            }
        };

        match dispatch {
            Dispatch::ChooseMethod {
                provider_id,
                domain,
                only_account,
            } => {
                let chosen = input.trim();
                ensure!(
                    !only_account || !chosen.eq_ignore_ascii_case("api_key"),
                    "API key is not an account sign-in method"
                );
                let spec = resolve_provider(&provider_id)
                    .with_context(|| format!("unknown auth provider: {provider_id}"))?;
                let next = self
                    .begin_method(flow_id, spec, chosen, domain.as_deref())
                    .await?;
                let snapshot = next.view.lock().await.clone();
                let mut guard = self.flows.lock().await;
                guard.insert(flow_id.to_owned(), next);
                Ok(snapshot)
            }
            Dispatch::ApiKey {
                provider_id,
                step,
                mut key,
                mut env,
                domain,
                view,
            } => {
                let next_step = match step {
                    ApiKeyStep::Secret => {
                        let secret = input.trim();
                        ensure!(
                            !secret.is_empty() && secret.bytes().all(|b| b.is_ascii_graphic()),
                            "API key must be non-empty printable ASCII without whitespace"
                        );
                        key = Some(secret.to_owned());
                        match provider_id.as_str() {
                            "azure" => {
                                if let Some(raw_domain) =
                                    domain.as_deref().map(str::trim).filter(|s| !s.is_empty())
                                {
                                    let normalized = normalize_azure_endpoint(raw_domain)?;
                                    env.insert("AZURE_OPENAI_BASE_URL".into(), normalized);
                                    None
                                } else if has_nonempty_env("AZURE_OPENAI_BASE_URL")
                                    || has_nonempty_env("AZURE_OPENAI_RESOURCE_NAME")
                                {
                                    None
                                } else {
                                    Some(ApiKeyStep::AzureEndpoint)
                                }
                            }
                            "cloudflare-workers-ai" => {
                                if has_nonempty_env("CLOUDFLARE_ACCOUNT_ID") {
                                    None
                                } else {
                                    Some(ApiKeyStep::CloudflareAccountId)
                                }
                            }
                            "cloudflare-ai-gateway" => {
                                if !has_nonempty_env("CLOUDFLARE_ACCOUNT_ID") {
                                    Some(ApiKeyStep::CloudflareAccountId)
                                } else if !has_nonempty_env("CLOUDFLARE_GATEWAY_ID") {
                                    Some(ApiKeyStep::CloudflareGatewayId)
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        }
                    }
                    ApiKeyStep::AzureEndpoint => {
                        let normalized = normalize_azure_endpoint(input)?;
                        env.insert("AZURE_OPENAI_BASE_URL".into(), normalized);
                        None
                    }
                    ApiKeyStep::CloudflareAccountId => {
                        let account_id = validate_cloudflare_id(input, "Cloudflare account ID")?;
                        env.insert("CLOUDFLARE_ACCOUNT_ID".into(), account_id);
                        if provider_id == "cloudflare-ai-gateway"
                            && !has_nonempty_env("CLOUDFLARE_GATEWAY_ID")
                        {
                            Some(ApiKeyStep::CloudflareGatewayId)
                        } else {
                            None
                        }
                    }
                    ApiKeyStep::CloudflareGatewayId => {
                        let gateway_id = validate_cloudflare_id(input, "Cloudflare AI Gateway ID")?;
                        env.insert("CLOUDFLARE_GATEWAY_ID".into(), gateway_id);
                        None
                    }
                };

                if let Some(next_step) = next_step {
                    let (instructions, label, placeholder) = match next_step {
                        ApiKeyStep::AzureEndpoint => (
                            "Enter your Azure OpenAI endpoint URL or resource name:",
                            "Azure OpenAI base URL or resource name",
                            "https://your-resource.openai.azure.com or your-resource",
                        ),
                        ApiKeyStep::CloudflareAccountId => (
                            "Enter your Cloudflare account ID:",
                            "Cloudflare account ID",
                            "Cloudflare account ID",
                        ),
                        ApiKeyStep::CloudflareGatewayId => (
                            "Enter your Cloudflare AI Gateway ID:",
                            "Cloudflare AI Gateway ID",
                            "my-gateway",
                        ),
                        ApiKeyStep::Secret => unreachable!("next_step is never Secret"),
                    };
                    let mut v = view.lock().await;
                    v.phase = AuthFlowPhase::PromptText;
                    v.instructions = Some(instructions.into());
                    v.prompt_label = Some(label.into());
                    v.prompt_placeholder = Some(placeholder.into());
                    v.secret_input = false;
                    v.error = None;
                    let snapshot = v.clone();
                    drop(v);
                    if let Some(flow) = self.flows.lock().await.get_mut(flow_id) {
                        flow.action = FlowAction::ApiKey {
                            provider_id,
                            step: next_step,
                            key,
                            env,
                            domain,
                        };
                    }
                    return Ok(snapshot);
                }

                let final_key = key.context("API key missing")?;
                AuthStore::mutate(&self.profile_dir, |map| {
                    map.insert(
                        provider_id.clone(),
                        StoredCredential::ApiKey {
                            key: final_key,
                            env,
                        },
                    );
                    Ok(())
                })?;
                let mut v = view.lock().await;
                v.phase = AuthFlowPhase::Completed;
                v.instructions = Some("API key saved.".into());
                v.prompt_label = None;
                v.prompt_placeholder = None;
                v.secret_input = false;
                v.error = None;
                let snapshot = v.clone();
                drop(v);
                if let Some(flow) = self.flows.lock().await.get_mut(flow_id) {
                    flow.action = FlowAction::Done;
                }
                Ok(snapshot)
            }
            Dispatch::EnterpriseDomain => {
                let spec = resolve_provider("github-copilot").context("unknown provider")?;
                let next = self
                    .start_copilot_device(flow_id, spec, "enterprise", Some(input))
                    .await?;
                let snapshot = next.view.lock().await.clone();
                self.flows.lock().await.insert(flow_id.to_owned(), next);
                Ok(snapshot)
            }
            Dispatch::CopyCodeAnthropic { verifier, view } => {
                {
                    let mut v = view.lock().await;
                    v.phase = AuthFlowPhase::Exchanging;
                    v.instructions = Some("Exchanging authorization code for tokens...".into());
                }
                let endpoints = self.load_endpoints()?;
                let res = exchange_anthropic_manual_input(
                    &self.client,
                    &endpoints,
                    &verifier,
                    ANTHROPIC_COPY_CODE_REDIRECT_URI,
                    input,
                )
                .await;
                let mut v = view.lock().await;
                match res {
                    Ok(cred) => {
                        let account = cred.account_hint();
                        AuthStore::mutate(&self.profile_dir, |map| {
                            map.insert("anthropic".into(), cred);
                            Ok(())
                        })?;
                        v.phase = AuthFlowPhase::Completed;
                        v.account = account;
                        v.error = None;
                        v.instructions = Some("Signed in to Anthropic.".into());
                    }
                    Err(err) => {
                        v.phase = AuthFlowPhase::Failed;
                        v.error = Some(err.to_string());
                    }
                }
                let snapshot = v.clone();
                drop(v);
                if let Some(flow) = self.flows.lock().await.get_mut(flow_id) {
                    flow.action = FlowAction::Done;
                }
                Ok(snapshot)
            }
            Dispatch::BackgroundManual { view, done_notify } => {
                // Wait briefly for the background exchange to finish so callers get
                // the completed/failed view immediately in the common fast path.
                let _ = timeout(Duration::from_secs(5), done_notify.notified()).await;
                let snapshot = view.lock().await.clone();
                Ok(snapshot)
            }
        }
    }

    pub(crate) async fn cancel(&self, flow_id: &str) -> Result<AuthReply> {
        let mut guard = self.flows.lock().await;
        Self::prune_expired_locked(&mut guard).await;
        if let Some(mut flow) = guard.remove(flow_id) {
            flow.abort();
        }
        Ok(AuthReply::Cancelled {
            flow_id: flow_id.to_owned(),
        })
    }

    pub(crate) async fn logout(&self, provider: &str) -> Result<(String, bool, bool)> {
        let endpoints = self.load_endpoints()?;
        logout_inner(&self.profile_dir, &self.client, &endpoints, provider).await
    }

    /// Ensures the stored OAuth credential for `provider_id` is fresh (not within
    /// 5 minutes of expiry and not equal to `force_replace`). Uses a per-provider
    /// lock so concurrent 401s never double-rotate an already-refreshed token.
    pub(crate) async fn ensure_fresh_credential(
        profile_dir: &Path,
        client: &Client,
        provider_id: &str,
        force_replace: Option<&str>,
    ) -> Result<Option<StoredCredential>> {
        let endpoints = OAuthEndpoints::load()?;
        ensure_fresh_credential_inner(
            profile_dir,
            client,
            &endpoints,
            provider_id,
            force_replace,
            None,
        )
        .await
    }

    async fn begin_method(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
        method_id: &str,
        domain: Option<&str>,
    ) -> Result<ManagedFlow> {
        let methods = method_infos(spec);
        let method = methods
            .iter()
            .find(|m| m.id == method_id)
            .with_context(|| format!("unknown auth method '{method_id}' for {}", spec.id))?;
        ensure!(
            method.available,
            "{}",
            method
                .unavailable_reason
                .as_deref()
                .unwrap_or("auth method unavailable")
        );

        if method.kind == "api_key" {
            return Ok(begin_api_key_flow(
                flow_id,
                spec.id,
                spec.name,
                &method.label,
                domain,
            ));
        }

        match (spec.id, method_id) {
            ("anthropic", "browser") => self.start_anthropic_browser(flow_id, spec).await,
            ("anthropic", "copy_code") => self.start_anthropic_copy_code(flow_id, spec).await,
            ("openai-codex", "browser") => self.start_codex_browser(flow_id, spec).await,
            ("openai-codex", "device") => self.start_codex_device(flow_id, spec).await,
            ("openai", "browser") => self.start_openai_browser(flow_id, spec).await,
            ("github-copilot", "device") => {
                self.start_copilot_device(flow_id, spec, "device", None)
                    .await
            }
            ("github-copilot", "enterprise") => {
                if let Some(domain) = domain {
                    self.start_copilot_device(flow_id, spec, "enterprise", Some(domain))
                        .await
                } else {
                    let view = AuthFlowView {
                        flow_id: flow_id.to_owned(),
                        provider: spec.id.to_owned(),
                        provider_name: spec.name.to_owned(),
                        method: "enterprise".into(),
                        phase: AuthFlowPhase::PromptText,
                        methods: vec![],
                        auth_url: None,
                        user_code: None,
                        instructions: Some(
                            "Enter your GitHub Enterprise domain (leave blank for github.com):"
                                .into(),
                        ),
                        prompt_label: Some("GitHub Enterprise domain".into()),
                        prompt_placeholder: Some("company.ghe.com".into()),
                        secret_input: false,
                        error: None,
                        account: None,
                        active_provider: None,
                        available_providers: vec![],
                    };
                    Ok(ManagedFlow {
                        created_at: Instant::now(),
                        view: Arc::new(Mutex::new(view)),
                        done_notify: Arc::new(Notify::new()),
                        action: FlowAction::EnterpriseDomain,
                    })
                }
            }
            ("kimi-coding", "device") => self.start_kimi_device(flow_id, spec).await,
            ("xai", "device") => self.start_xai_device(flow_id, spec).await,
            ("xai", "browser") => self.start_xai_browser(flow_id, spec).await,
            ("openrouter", "browser") => self.start_openrouter_browser(flow_id, spec).await,
            ("meta", "device") => self.start_meta_device(flow_id, spec).await,
            ("vercel-gateway", "device") => self.start_vercel_device(flow_id, spec).await,
            ("google", "browser") => self.start_google_browser(flow_id, spec).await,
            _ => bail!("unsupported auth method '{method_id}' for {}", spec.id),
        }
    }

    async fn start_anthropic_copy_code(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let pkce = PkcePair::generate()?;
        let query = form_encode(&[
            ("code", "true"),
            ("client_id", ANTHROPIC_CLIENT_ID),
            ("response_type", "code"),
            ("redirect_uri", ANTHROPIC_COPY_CODE_REDIRECT_URI),
            ("scope", ANTHROPIC_SCOPES),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("state", &pkce.verifier),
        ]);
        let auth_url = format!("{}?{query}", endpoints.anthropic_authorize());
        let view = AuthFlowView {
            flow_id: flow_id.to_owned(),
            provider: spec.id.to_owned(),
            provider_name: spec.name.to_owned(),
            method: "copy_code".into(),
            phase: AuthFlowPhase::Browser,
            methods: vec![],
            auth_url: Some(auth_url),
            user_code: None,
            instructions: Some(
                "Complete login in your browser, then copy the code Anthropic shows and paste it here."
                    .into(),
            ),
            prompt_label: Some("Authorization code".into()),
            prompt_placeholder: Some("code#state".into()),
            secret_input: false,
            error: None,
            account: None,
            active_provider: None,
            available_providers: vec![],
        };
        Ok(ManagedFlow {
            created_at: Instant::now(),
            view: Arc::new(Mutex::new(view)),
            done_notify: Arc::new(Notify::new()),
            action: FlowAction::CopyCodeAnthropic {
                verifier: pkce.verifier,
            },
        })
    }

    async fn start_anthropic_browser(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let pkce = PkcePair::generate()?;
        let preferred_port = if endpoints.test_base.is_some() {
            0
        } else {
            ANTHROPIC_CALLBACK_PORT
        };
        let bound = CallbackServer::bind(CallbackOptions {
            host: "127.0.0.1".into(),
            port: preferred_port,
            fallback_ephemeral: true,
            path: "/callback".into(),
            redirect_host: "localhost".into(),
            expected_state: Some(pkce.verifier.clone()),
            require_client_id: false,
            provider_name: "Anthropic".into(),
        })
        .await
        .ok();
        let redirect_uri = bound
            .as_ref()
            .map(|(s, _)| s.redirect_uri.clone())
            .unwrap_or_else(|| format!("http://localhost:{ANTHROPIC_CALLBACK_PORT}/callback"));

        let query = form_encode(&[
            ("code", "true"),
            ("client_id", ANTHROPIC_CLIENT_ID),
            ("response_type", "code"),
            ("redirect_uri", &redirect_uri),
            ("scope", ANTHROPIC_SCOPES),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("state", &pkce.verifier),
        ]);
        let auth_url = format!("{}?{query}", endpoints.anthropic_authorize());

        let (view, done_notify, manual_tx, manual_rx, cancel_tx, cancel_rx) =
            new_browser_flow_handles(
                flow_id,
                spec,
                "browser",
                auth_url,
                "Complete login in your browser. If the browser is on another machine, paste the final redirect URL or code#state here.",
                &redirect_uri,
            );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let task = tokio::spawn(async move {
            let (mut server, cb_rx) = match bound {
                Some((s, r)) => (Some(s), Some(r)),
                None => (None, None),
            };
            let result = async {
                let code_and_state = race_callback_or_manual(cb_rx, manual_rx, cancel_rx).await?;
                if let Some(s) = server.as_mut() {
                    s.close();
                }
                set_exchanging(&view_bg, "Exchanging authorization code for tokens...").await;
                let (code, state) = match code_and_state {
                    BrowserInput::Callback(cb) => {
                        (cb.code, cb.state.unwrap_or(pkce.verifier.clone()))
                    }
                    BrowserInput::Manual(raw) => {
                        let parsed = parse_authorization_input(&raw);
                        if let Some(err) = parsed.error {
                            let desc = parsed.error_description.unwrap_or(err);
                            bail!("Anthropic authorization failed: {desc}");
                        }
                        if let Some(st) = parsed.state.as_deref() {
                            ensure!(st == pkce.verifier, "OAuth state mismatch");
                        }
                        let code = parsed.code.context("Missing authorization code")?;
                        (code, parsed.state.unwrap_or(pkce.verifier.clone()))
                    }
                };
                exchange_anthropic_code(
                    &client,
                    &endpoints,
                    &code,
                    &state,
                    &pkce.verifier,
                    &redirect_uri,
                )
                .await
            }
            .await;
            finish_background_flow(&profile_dir, "anthropic", &view_bg, &notify_bg, result).await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: Some(manual_tx),
                cancel_tx,
                task,
            },
        })
    }

    async fn start_codex_browser(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let pkce = PkcePair::generate()?;
        let state = random_hex(16)?;
        let preferred_port = if endpoints.test_base.is_some() {
            0
        } else {
            CODEX_CALLBACK_PORT
        };
        let bound = CallbackServer::bind(CallbackOptions {
            host: "127.0.0.1".into(),
            port: preferred_port,
            fallback_ephemeral: false,
            path: "/auth/callback".into(),
            redirect_host: "localhost".into(),
            expected_state: Some(state.clone()),
            require_client_id: false,
            provider_name: "OpenAI Codex".into(),
        })
        .await
        .ok();
        let redirect_uri = bound
            .as_ref()
            .map(|(s, _)| s.redirect_uri.clone())
            .unwrap_or_else(|| CODEX_REDIRECT_URI.to_owned());

        let query = form_encode(&[
            ("response_type", "code"),
            ("client_id", CODEX_CLIENT_ID),
            ("redirect_uri", &redirect_uri),
            ("scope", CODEX_SCOPE),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", "pi"),
        ]);
        let auth_url = format!("{}?{query}", endpoints.codex_authorize());

        let (view, done_notify, manual_tx, manual_rx, cancel_tx, cancel_rx) =
            new_browser_flow_handles(
                flow_id,
                spec,
                "browser",
                auth_url,
                "Complete login in your browser. If the callback does not complete, paste the redirect URL or code here.",
                &redirect_uri,
            );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let task = tokio::spawn(async move {
            let (mut server, cb_rx) = match bound {
                Some((s, r)) => (Some(s), Some(r)),
                None => (None, None),
            };
            let result = async {
                let input = race_callback_or_manual(cb_rx, manual_rx, cancel_rx).await?;
                if let Some(s) = server.as_mut() {
                    s.close();
                }
                set_exchanging(
                    &view_bg,
                    "Exchanging authorization code for Codex tokens...",
                )
                .await;
                let code = match input {
                    BrowserInput::Callback(cb) => cb.code,
                    BrowserInput::Manual(raw) => {
                        let parsed = parse_authorization_input(&raw);
                        if let Some(err) = parsed.error {
                            let desc = parsed.error_description.unwrap_or(err);
                            bail!("OpenAI Codex authorization failed: {desc}");
                        }
                        if let Some(st) = parsed.state.as_deref() {
                            ensure!(st == state, "OAuth state mismatch");
                        }
                        parsed.code.context("Missing authorization code")?
                    }
                };
                exchange_codex_code(&client, &endpoints, &code, &pkce.verifier, &redirect_uri).await
            }
            .await;
            finish_background_flow(&profile_dir, "openai-codex", &view_bg, &notify_bg, result)
                .await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: Some(manual_tx),
                cancel_tx,
                task,
            },
        })
    }

    async fn start_codex_device(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let resp = self
            .client
            .post(endpoints.codex_device_usercode())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .json(&json!({ "client_id": CODEX_CLIENT_ID }))
            .send()
            .await
            .context("OpenAI Codex device code request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("OpenAI Codex device code request failed ({status}): {text}");
        }
        let body: Value = resp
            .json()
            .await
            .context("invalid OpenAI Codex device code response")?;
        let device_auth_id = required_str(&body, "device_auth_id")?;
        let user_code = required_str(&body, "user_code")?;
        let interval_secs = parse_flexible_number(&body["interval"]).unwrap_or(5);
        let verification_uri = trusted_auth_url(
            &endpoints.codex_device_verification_uri(),
            endpoints.allow_loopback_http(),
        )?;

        let (view, done_notify, cancel_tx, mut cancel_rx) = new_device_flow_handles(
            flow_id,
            spec,
            "device",
            verification_uri,
            user_code.clone(),
            "Open the verification link and enter the one-time code.",
        );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let fast_test = endpoints.test_base.is_some();
        let task = tokio::spawn(async move {
            let result = async {
                let mut interval_ms = initial_poll_interval_ms(interval_secs, fast_test);
                let deadline = Instant::now() + Duration::from_secs(15 * 60);
                let (auth_code, code_verifier) = loop {
                    if Instant::now() >= deadline {
                        bail!("OpenAI Codex device code login timed out");
                    }
                    let resp = client
                        .post(endpoints.codex_device_token())
                        .header(CONTENT_TYPE, "application/json")
                        .header(ACCEPT, "application/json")
                        .json(&json!({
                            "device_auth_id": device_auth_id,
                            "user_code": user_code,
                        }))
                        .send()
                        .await
                        .context("OpenAI Codex device poll failed")?;
                    let status = resp.status();
                    if status.is_success() {
                        let json: Value = resp.json().await?;
                        let code = required_str(&json, "authorization_code")?;
                        let verifier = required_str(&json, "code_verifier")?;
                        break (code, verifier);
                    }
                    if status.as_u16() == 403 || status.as_u16() == 404 {
                        sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        continue;
                    }
                    let text = resp.text().await.unwrap_or_default();
                    let err_code = serde_json::from_str::<Value>(&text).ok().and_then(|v| {
                        v.get("error").and_then(|e| {
                            e.as_str()
                                .or_else(|| e.get("code").and_then(Value::as_str))
                                .map(str::to_owned)
                        })
                    });
                    match err_code.as_deref() {
                        Some("deviceauth_authorization_pending" | "authorization_pending") => {
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("slow_down") => {
                            interval_ms = bump_slow_down_ms(interval_ms, None, fast_test);
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        _ => bail!("OpenAI Codex device auth failed ({status}): {text}"),
                    }
                };
                set_exchanging(&view_bg, "Exchanging device authorization code...").await;
                exchange_codex_code(
                    &client,
                    &endpoints,
                    &auth_code,
                    &code_verifier,
                    CODEX_DEVICE_REDIRECT_URI,
                )
                .await
            }
            .await;
            finish_background_flow(&profile_dir, "openai-codex", &view_bg, &notify_bg, result)
                .await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: None,
                cancel_tx,
                task,
            },
        })
    }

    async fn start_openai_browser(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let pkce = PkcePair::generate()?;
        let state = random_base64url(32)?;
        let nonce = random_base64url(32)?;
        let host_id = format!("urn:uuid:{}", Uuid::new_v4());

        let preferred_port = if endpoints.test_base.is_some() {
            0
        } else {
            OPENAI_CALLBACK_PORT
        };
        let bound = CallbackServer::bind(CallbackOptions {
            host: "127.0.0.1".into(),
            port: preferred_port,
            fallback_ephemeral: false,
            path: "/auth/callback".into(),
            redirect_host: "127.0.0.1".into(),
            expected_state: Some(state.clone()),
            require_client_id: true,
            provider_name: "OpenAI".into(),
        })
        .await;
        let (server, cb_rx) = match bound {
            Ok(pair) => pair,
            Err(err) => {
                bail!(
                    "Port {OPENAI_CALLBACK_PORT} is unavailable ({err}). Cancel any in-progress login and try again."
                );
            }
        };
        let redirect_uri = if endpoints.test_base.is_some() {
            server.redirect_uri.clone()
        } else {
            OPENAI_REDIRECT_URI.to_owned()
        };

        let query = form_encode(&[
            ("client_id", OPENAI_DYNAMIC_CLIENT_ID),
            ("agent_name_hint", "xh"),
            ("ext_agent_host_id", &host_id),
            ("response_type", "code"),
            ("redirect_uri", &redirect_uri),
            ("resource", OPENAI_RESOURCE),
            ("scope", OPENAI_SCOPE),
            ("state", &state),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("nonce", &nonce),
        ]);
        let auth_url = format!("{}?{query}", endpoints.openai_authorize());

        let (view, done_notify, manual_tx, manual_rx, cancel_tx, cancel_rx) =
            new_browser_flow_handles(
                flow_id,
                spec,
                "browser",
                auth_url,
                "Complete sign-in with ChatGPT in your browser, or paste the final redirect URL here.",
                &redirect_uri,
            );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let task = tokio::spawn(async move {
            let mut server = server;
            let result = async {
                let input = race_callback_or_manual(Some(cb_rx), manual_rx, cancel_rx).await?;
                server.close();
                set_exchanging(&view_bg, "Exchanging ChatGPT authorization code...").await;
                let (code, issued_client_id) = match input {
                    BrowserInput::Callback(cb) => (
                        cb.code,
                        cb.client_id
                            .context("OpenAI callback did not return an issued client_id")?,
                    ),
                    BrowserInput::Manual(raw) => {
                        let parsed = parse_authorization_input(&raw);
                        if let Some(err) = parsed.error {
                            let desc = parsed.error_description.unwrap_or(err);
                            bail!("ChatGPT authorization failed: {desc}");
                        }
                        ensure!(
                            parsed.state.as_deref() == Some(state.as_str()),
                            "OAuth state mismatch"
                        );
                        let code = parsed.code.context("Missing authorization code")?;
                        let cid = parsed
                            .client_id
                            .context("Callback URL did not contain an issued client_id")?;
                        (code, cid)
                    }
                };
                exchange_openai_direct_code(
                    &client,
                    &endpoints,
                    &code,
                    &pkce.verifier,
                    &issued_client_id,
                    &redirect_uri,
                )
                .await
            }
            .await;
            finish_background_flow(&profile_dir, "openai", &view_bg, &notify_bg, result).await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: Some(manual_tx),
                cancel_tx,
                task,
            },
        })
    }

    async fn start_copilot_device(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
        method_id: &str,
        domain_input: Option<&str>,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let enterprise_domain = parse_enterprise_domain(domain_input)?;
        let domain = enterprise_domain
            .as_deref()
            .unwrap_or("github.com")
            .to_owned();

        let body = form_encode(&[("client_id", COPILOT_CLIENT_ID), ("scope", "read:user")]);
        let resp = self
            .client
            .post(endpoints.copilot_device_code(&domain))
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(USER_AGENT, COPILOT_USER_AGENT)
            .body(body)
            .send()
            .await
            .context("GitHub Copilot device code request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("GitHub Copilot device code failed ({status}): {text}");
        }
        let json: Value = resp
            .json()
            .await
            .context("invalid GitHub Copilot device code response")?;
        let device_code = required_str(&json, "device_code")?;
        let user_code = required_str(&json, "user_code")?;
        let verification_uri = trusted_auth_url(
            &required_str(&json, "verification_uri")?,
            endpoints.allow_loopback_http(),
        )?;
        let interval_secs = json["interval"].as_i64().unwrap_or(5);
        let expires_in = json["expires_in"].as_i64().unwrap_or(900).max(1) as u64;

        let (view, done_notify, cancel_tx, mut cancel_rx) = new_device_flow_handles(
            flow_id,
            spec,
            method_id,
            verification_uri,
            user_code,
            &format!("Open the link on {domain} and enter the code to authorize GitHub Copilot."),
        );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let fast_test = endpoints.test_base.is_some();
        let task = tokio::spawn(async move {
            let result = async {
                let mut interval_ms = initial_poll_interval_ms(interval_secs, fast_test);
                let deadline = Instant::now() + Duration::from_secs(expires_in);
                if interval_ms > 0 {
                    sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                }
                let github_token = loop {
                    if Instant::now() >= deadline {
                        bail!("GitHub Copilot device code timed out");
                    }
                    let form = form_encode(&[
                        ("client_id", COPILOT_CLIENT_ID),
                        ("device_code", &device_code),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ]);
                    let resp = client
                        .post(endpoints.copilot_access_token(&domain))
                        .header(ACCEPT, "application/json")
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .header(USER_AGENT, COPILOT_USER_AGENT)
                        .body(form)
                        .send()
                        .await
                        .context("GitHub Copilot token poll failed")?;
                    if !resp.status().is_success() {
                        let status = resp.status();
                        let text = resp.text().await.unwrap_or_default();
                        bail!("GitHub Copilot token poll failed ({status}): {text}");
                    }
                    let data: Value = resp.json().await?;
                    if let Some(tok) = data["access_token"].as_str().filter(|s| !s.is_empty()) {
                        break tok.to_owned();
                    }
                    match data["error"].as_str() {
                        Some("authorization_pending") => {
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("slow_down") => {
                            let server_interval = data["interval"].as_i64();
                            interval_ms =
                                bump_slow_down_ms(interval_ms, server_interval, fast_test);
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some(err) => {
                            let desc = data["error_description"]
                                .as_str()
                                .map(|d| format!(": {d}"))
                                .unwrap_or_default();
                            bail!("GitHub Copilot login failed: {err}{desc}");
                        }
                        None => bail!("Invalid GitHub Copilot device token response"),
                    }
                };

                set_exchanging(&view_bg, "Exchanging GitHub token for Copilot session...").await;
                exchange_copilot_session(
                    &client,
                    &endpoints,
                    &github_token,
                    enterprise_domain.as_deref(),
                    true,
                )
                .await
            }
            .await;
            finish_background_flow(&profile_dir, "github-copilot", &view_bg, &notify_bg, result)
                .await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: None,
                cancel_tx,
                task,
            },
        })
    }

    async fn start_kimi_device(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let body = form_encode(&[("client_id", KIMI_CLIENT_ID)]);
        let resp = self
            .client
            .post(endpoints.kimi_device_auth())
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .context("Kimi Code device authorization request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Kimi Code device authorization failed ({status}): {text}");
        }
        let json: Value = resp
            .json()
            .await
            .context("invalid Kimi Code device authorization response")?;
        let device_code = required_str(&json, "device_code")?;
        let user_code = required_str(&json, "user_code")?;
        let raw_uri = json["verification_uri_complete"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| json["verification_uri"].as_str())
            .context("missing verification_uri in Kimi Code response")?;
        let verification_uri = trusted_auth_url(raw_uri, endpoints.allow_loopback_http())?;
        let interval_secs = json["interval"].as_i64().unwrap_or(5);
        let expires_in = json["expires_in"].as_i64().unwrap_or(900).max(1) as u64;

        let (view, done_notify, cancel_tx, mut cancel_rx) = new_device_flow_handles(
            flow_id,
            spec,
            "device",
            verification_uri,
            user_code,
            "Open the Kimi Code verification link to authorize this device.",
        );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let fast_test = endpoints.test_base.is_some();
        let task = tokio::spawn(async move {
            let result = async {
                let mut interval_ms = initial_poll_interval_ms(interval_secs, fast_test);
                let deadline = Instant::now() + Duration::from_secs(expires_in);
                if interval_ms > 0 {
                    sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                }
                loop {
                    if Instant::now() >= deadline {
                        bail!("Kimi Code device authorization timed out");
                    }
                    let form = form_encode(&[
                        ("client_id", KIMI_CLIENT_ID),
                        ("device_code", &device_code),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ]);
                    let resp = client
                        .post(endpoints.kimi_token())
                        .header(ACCEPT, "application/json")
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(form)
                        .send()
                        .await
                        .context("Kimi Code device token poll failed")?;
                    let status = resp.status();
                    if status.is_server_error() {
                        let text = resp.text().await.unwrap_or_default();
                        bail!("Kimi Code device token request failed ({status}): {text}");
                    }
                    let data: Value = resp.json().await.unwrap_or(Value::Null);
                    if status.is_success() && data["access_token"].is_string() {
                        return parse_standard_oauth_token(&data, None);
                    }
                    match data["error"].as_str() {
                        Some("authorization_pending") => {
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("slow_down") => {
                            interval_ms = bump_slow_down_ms(
                                interval_ms,
                                data["interval"].as_i64(),
                                fast_test,
                            );
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("expired_token") => {
                            bail!("Kimi Code device authorization expired. Restart login.");
                        }
                        Some("access_denied") => bail!("Kimi Code login was denied."),
                        other => {
                            let desc = data["error_description"]
                                .as_str()
                                .map(|d| format!(": {d}"))
                                .unwrap_or_default();
                            bail!(
                                "Kimi Code device token failed ({status}): {}{desc}",
                                other.unwrap_or("unknown_error")
                            );
                        }
                    }
                }
            }
            .await;
            finish_background_flow(&profile_dir, "kimi-coding", &view_bg, &notify_bg, result).await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: None,
                cancel_tx,
                task,
            },
        })
    }

    async fn start_xai_device(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let body = form_encode(&[
            ("client_id", XAI_CLIENT_ID),
            ("scope", XAI_SCOPE),
            ("referrer", "pi"),
        ]);
        let resp = self
            .client
            .post(endpoints.xai_device_code())
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .context("xAI device code request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("xAI device authorization failed ({status}): {text}");
        }
        let json: Value = resp
            .json()
            .await
            .context("invalid xAI device authorization response")?;
        let device_code = required_str(&json, "device_code")?;
        let user_code = required_str(&json, "user_code")?;
        let raw_uri = json["verification_uri_complete"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| json["verification_uri"].as_str())
            .context("missing verification_uri in xAI response")?;
        let verification_uri = trusted_auth_url(raw_uri, endpoints.allow_loopback_http())?;
        let interval_secs = json["interval"].as_i64().unwrap_or(5);
        let expires_in = json["expires_in"].as_i64().unwrap_or(900).max(1) as u64;

        let (view, done_notify, cancel_tx, mut cancel_rx) = new_device_flow_handles(
            flow_id,
            spec,
            "device",
            verification_uri,
            user_code,
            "Open the xAI link and enter the code to authorize SuperGrok / X Premium.",
        );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let fast_test = endpoints.test_base.is_some();
        let task = tokio::spawn(async move {
            let result = async {
                let mut interval_ms = initial_poll_interval_ms(interval_secs, fast_test);
                let deadline = Instant::now() + Duration::from_secs(expires_in);
                if interval_ms > 0 {
                    sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                }
                loop {
                    if Instant::now() >= deadline {
                        bail!("xAI device code timed out");
                    }
                    let form = form_encode(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("client_id", XAI_CLIENT_ID),
                        ("device_code", &device_code),
                    ]);
                    let resp = client
                        .post(endpoints.xai_token())
                        .header(ACCEPT, "application/json")
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(form)
                        .send()
                        .await
                        .context("xAI device token poll failed")?;
                    let status = resp.status();
                    let data: Value = resp.json().await.unwrap_or(Value::Null);
                    if status.is_success() {
                        return parse_standard_oauth_token(&data, None);
                    }
                    match data["error"].as_str() {
                        Some("authorization_pending") => {
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("slow_down") => {
                            interval_ms = bump_slow_down_ms(
                                interval_ms,
                                data["interval"].as_i64(),
                                fast_test,
                            );
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("access_denied" | "authorization_denied") => {
                            bail!("xAI device authorization was denied");
                        }
                        Some("expired_token") => bail!("xAI device code expired"),
                        other => {
                            let desc = data["error_description"]
                                .as_str()
                                .map(|d| format!(": {d}"))
                                .unwrap_or_default();
                            bail!(
                                "xAI device token polling failed ({status}): {}{desc}",
                                other.unwrap_or("unknown_error")
                            );
                        }
                    }
                }
            }
            .await;
            finish_background_flow(&profile_dir, "xai", &view_bg, &notify_bg, result).await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: None,
                cancel_tx,
                task,
            },
        })
    }

    async fn start_xai_browser(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let pkce = PkcePair::generate()?;
        let state = random_base64url(32)?;
        let (mut server, cb_rx) = CallbackServer::bind(CallbackOptions {
            host: "127.0.0.1".into(),
            port: 0,
            fallback_ephemeral: true,
            path: "/callback".into(),
            redirect_host: "127.0.0.1".into(),
            expected_state: Some(state.clone()),
            require_client_id: false,
            provider_name: "xAI".into(),
        })
        .await?;
        let redirect_uri = server.redirect_uri.clone();

        let query = form_encode(&[
            ("response_type", "code"),
            ("client_id", XAI_CLIENT_ID),
            ("redirect_uri", &redirect_uri),
            ("scope", XAI_SCOPE),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
            ("referrer", "fx"),
        ]);
        let auth_url = format!("{}?{query}", endpoints.xai_authorize());

        let (view, done_notify, manual_tx, manual_rx, cancel_tx, cancel_rx) =
            new_browser_flow_handles(
                flow_id,
                spec,
                "browser",
                auth_url,
                "Complete sign-in with xAI in your browser, or paste the callback URL / code here.",
                &redirect_uri,
            );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let task = tokio::spawn(async move {
            let result = async {
                let input = race_callback_or_manual(Some(cb_rx), manual_rx, cancel_rx).await?;
                server.close();
                set_exchanging(&view_bg, "Exchanging xAI authorization code...").await;
                let code = match input {
                    BrowserInput::Callback(cb) => cb.code,
                    BrowserInput::Manual(raw) => {
                        let parsed = parse_authorization_input(&raw);
                        if let Some(err) = parsed.error {
                            let desc = parsed.error_description.unwrap_or(err);
                            bail!("xAI authorization failed: {desc}");
                        }
                        if let Some(st) = parsed.state.as_deref() {
                            ensure!(st == state, "OAuth state mismatch");
                        }
                        parsed.code.context("Missing authorization code")?
                    }
                };
                let form = form_encode(&[
                    ("grant_type", "authorization_code"),
                    ("client_id", XAI_CLIENT_ID),
                    ("code", &code),
                    ("code_verifier", &pkce.verifier),
                    ("redirect_uri", &redirect_uri),
                ]);
                let resp = client
                    .post(endpoints.xai_token())
                    .header(ACCEPT, "application/json")
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(form)
                    .send()
                    .await
                    .context("xAI token exchange failed")?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    bail!("xAI token exchange failed ({status}): {text}");
                }
                let data: Value = resp.json().await?;
                parse_standard_oauth_token(&data, None)
            }
            .await;
            finish_background_flow(&profile_dir, "xai", &view_bg, &notify_bg, result).await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: Some(manual_tx),
                cancel_tx,
                task,
            },
        })
    }

    async fn start_openrouter_browser(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let pkce = PkcePair::generate()?;
        let path = format!("/oauth/callback/{}", Uuid::new_v4());
        let (mut server, cb_rx) = CallbackServer::bind(CallbackOptions {
            host: "127.0.0.1".into(),
            port: 0,
            fallback_ephemeral: true,
            path,
            redirect_host: "127.0.0.1".into(),
            expected_state: None,
            require_client_id: false,
            provider_name: "OpenRouter".into(),
        })
        .await?;
        let redirect_uri = server.redirect_uri.clone();

        let query = form_encode(&[
            ("callback_url", &redirect_uri),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
        ]);
        let auth_url = format!("{}?{query}", endpoints.openrouter_auth());

        let (view, done_notify, manual_tx, manual_rx, cancel_tx, cancel_rx) =
            new_browser_flow_handles(
                flow_id,
                spec,
                "browser",
                auth_url,
                "Complete sign-in with OpenRouter in your browser, or paste the callback URL / code here.",
                &redirect_uri,
            );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let task = tokio::spawn(async move {
            let result = async {
                let input = race_callback_or_manual(Some(cb_rx), manual_rx, cancel_rx).await?;
                server.close();
                set_exchanging(&view_bg, "Exchanging OpenRouter code for API key...").await;
                let code = match input {
                    BrowserInput::Callback(cb) => cb.code,
                    BrowserInput::Manual(raw) => {
                        let parsed = parse_authorization_input(&raw);
                        if let Some(err) = parsed.error {
                            let desc = parsed.error_description.unwrap_or(err);
                            bail!("OpenRouter authorization failed: {desc}");
                        }
                        parsed.code.context("Missing authorization code")?
                    }
                };
                let resp = client
                    .post(endpoints.openrouter_keys())
                    .header(ACCEPT, "application/json")
                    .header(CONTENT_TYPE, "application/json")
                    .json(&json!({
                        "code": code,
                        "code_verifier": pkce.verifier,
                        "code_challenge_method": "S256",
                    }))
                    .send()
                    .await
                    .context("OpenRouter key exchange failed")?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    bail!("OpenRouter key exchange failed ({status}): {text}");
                }
                let data: Value = resp.json().await?;
                let key = required_str(&data, "key")?;
                Ok(StoredCredential::Oauth {
                    access: key,
                    refresh: String::new(),
                    expires: i64::MAX / 2,
                    account_id: None,
                    email: None,
                    client_id: None,
                    enterprise_domain: None,
                    issuer: None,
                    base_url: None,
                    dpop_key: None,
                    dpop_nonce: None,
                    available_models: vec![],
                })
            }
            .await;
            finish_background_flow(&profile_dir, "openrouter", &view_bg, &notify_bg, result).await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: Some(manual_tx),
                cancel_tx,
                task,
            },
        })
    }

    async fn start_meta_device(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let body = form_encode(&[("client_id", META_CLIENT_ID)]);
        let resp = self
            .client
            .post(endpoints.meta_device_auth())
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .context("Meta device authorization request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Meta device authorization failed ({status}): {text}");
        }
        let json: Value = resp
            .json()
            .await
            .context("invalid Meta device authorization response")?;
        let device_code = required_str(&json, "device_code")?;
        let user_code = required_str(&json, "user_code")?;
        let raw_uri = json["verification_uri_complete"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| json["verification_uri"].as_str())
            .context("missing verification_uri in Meta response")?;
        let verification_uri = trusted_auth_url(raw_uri, endpoints.allow_loopback_http())?;
        let interval_secs = json["interval"].as_i64().unwrap_or(5);
        let expires_in = json["expires_in"].as_i64().unwrap_or(900).max(1) as u64;

        let (view, done_notify, cancel_tx, mut cancel_rx) = new_device_flow_handles(
            flow_id,
            spec,
            "device",
            verification_uri,
            user_code,
            "Open the Meta link and enter the code to authorize Muse.",
        );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let fast_test = endpoints.test_base.is_some();
        let task = tokio::spawn(async move {
            let result = async {
                let mut interval_ms = initial_poll_interval_ms(interval_secs, fast_test);
                let deadline = Instant::now() + Duration::from_secs(expires_in);
                if interval_ms > 0 {
                    sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                }
                let identity_token = loop {
                    if Instant::now() >= deadline {
                        bail!("Meta device authorization timed out");
                    }
                    let form = form_encode(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("device_code", &device_code),
                        ("client_id", META_CLIENT_ID),
                    ]);
                    let resp = client
                        .post(endpoints.meta_device_token())
                        .header(ACCEPT, "application/json")
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(form)
                        .send()
                        .await
                        .context("Meta device token poll failed")?;
                    let status = resp.status();
                    let data: Value = resp.json().await.unwrap_or(Value::Null);
                    if status.is_success()
                        && let Some(tok) = data["access_token"].as_str().filter(|s| !s.is_empty())
                    {
                        break tok.to_owned();
                    }
                    match data["error"].as_str() {
                        Some("authorization_pending") => {
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("slow_down") => {
                            interval_ms = bump_slow_down_ms(
                                interval_ms,
                                data["interval"].as_i64(),
                                fast_test,
                            );
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("access_denied") => bail!("Meta login was denied."),
                        Some("expired_token") => bail!("Meta device authorization expired."),
                        other => {
                            bail!(
                                "Meta device token request failed ({status}): {}",
                                other.unwrap_or("unknown_error")
                            );
                        }
                    }
                };
                set_exchanging(&view_bg, "Minting Meta Model API key...").await;
                mint_meta_api_key(&client, &endpoints, &identity_token).await
            }
            .await;
            finish_background_flow(&profile_dir, "meta", &view_bg, &notify_bg, result).await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: None,
                cancel_tx,
                task,
            },
        })
    }

    async fn start_vercel_device(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let endpoints = self.load_endpoints()?;
        let issuer = endpoints.vercel_issuer(None);
        let meta = discover_oidc(&self.client, &issuer, endpoints.allow_loopback_http()).await?;

        let body = form_encode(&[("client_id", VERCEL_CLIENT_ID), ("scope", VERCEL_SCOPE)]);
        let resp = self
            .client
            .post(&meta.device_authorization_endpoint)
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .context("Vercel device authorization request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Vercel device authorization failed ({status}): {text}");
        }
        let json: Value = resp
            .json()
            .await
            .context("invalid Vercel device authorization response")?;
        let device_code = required_str(&json, "device_code")?;
        let user_code = required_str(&json, "user_code")?;
        let raw_uri = json["verification_uri_complete"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| json["verification_uri"].as_str())
            .context("missing verification_uri in Vercel response")?;
        let verification_uri = trusted_auth_url(raw_uri, endpoints.allow_loopback_http())?;
        let interval_secs = json["interval"].as_i64().unwrap_or(5);
        let expires_in = json["expires_in"].as_i64().unwrap_or(900).max(1) as u64;

        let (view, done_notify, cancel_tx, mut cancel_rx) = new_device_flow_handles(
            flow_id,
            spec,
            "device",
            verification_uri,
            user_code,
            "Open the Vercel link and confirm the device code.",
        );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let fast_test = endpoints.test_base.is_some();
        let token_endpoint = meta.token_endpoint;
        let task = tokio::spawn(async move {
            let result = async {
                let mut interval_ms = initial_poll_interval_ms(interval_secs, fast_test);
                let deadline = Instant::now() + Duration::from_secs(expires_in);
                if interval_ms > 0 {
                    sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                }
                loop {
                    if Instant::now() >= deadline {
                        bail!("Vercel device authorization timed out");
                    }
                    let form = form_encode(&[
                        ("client_id", VERCEL_CLIENT_ID),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("device_code", &device_code),
                    ]);
                    let resp = client
                        .post(&token_endpoint)
                        .header(ACCEPT, "application/json")
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(form)
                        .send()
                        .await
                        .context("Vercel device token poll failed")?;
                    let status = resp.status();
                    let data: Value = resp.json().await.unwrap_or(Value::Null);
                    if status.is_success() {
                        let mut cred = parse_standard_oauth_token(&data, None)?;
                        if let StoredCredential::Oauth {
                            issuer: ref mut stored_issuer,
                            client_id: ref mut stored_cid,
                            account_id: ref mut stored_acct,
                            ..
                        } = cred
                        {
                            *stored_issuer = Some(issuer.clone());
                            *stored_cid = Some(VERCEL_CLIENT_ID.to_owned());
                            if stored_acct.is_none() {
                                *stored_acct = data["id_token"].as_str().and_then(extract_jwt_sub);
                            }
                        }
                        return Ok(cred);
                    }
                    match data["error"].as_str() {
                        Some("authorization_pending") => {
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("slow_down") => {
                            interval_ms = bump_slow_down_ms(
                                interval_ms,
                                data["interval"].as_i64(),
                                fast_test,
                            );
                            sleep_or_cancel(interval_ms, &mut cancel_rx).await?;
                        }
                        Some("access_denied") => bail!("Vercel login was denied."),
                        Some("expired_token") => bail!("Vercel device code expired."),
                        other => {
                            bail!(
                                "Vercel device token poll failed ({status}): {}",
                                other.unwrap_or("unknown_error")
                            );
                        }
                    }
                }
            }
            .await;
            finish_background_flow(&profile_dir, "vercel-gateway", &view_bg, &notify_bg, result)
                .await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: None,
                cancel_tx,
                task,
            },
        })
    }

    async fn start_google_browser(
        &self,
        flow_id: &str,
        spec: &'static ProviderSpec,
    ) -> Result<ManagedFlow> {
        let client_secret = google_client_secret()
            .context("Set XH_GOOGLE_OAUTH_CLIENT_SECRET (or use Gemini API key)")?;
        let client_id = google_client_id();
        let endpoints = self.load_endpoints()?;
        let pkce = PkcePair::generate()?;
        let state = random_base64url(32)?;
        let nonce = random_base64url(32)?;
        let (dpop_pair, dpop_pkcs8) = DpopKeyPair::generate()?;

        let (mut server, cb_rx) = CallbackServer::bind(CallbackOptions {
            host: "127.0.0.1".into(),
            port: 0,
            fallback_ephemeral: true,
            path: "/oauth2callback".into(),
            redirect_host: "127.0.0.1".into(),
            expected_state: Some(state.clone()),
            require_client_id: false,
            provider_name: "Google".into(),
        })
        .await?;
        let redirect_uri = server.redirect_uri.clone();

        let query = form_encode(&[
            ("response_type", "code"),
            ("client_id", &client_id),
            ("redirect_uri", &redirect_uri),
            ("scope", GOOGLE_SCOPES),
            ("code_challenge", &pkce.challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
            ("nonce", &nonce),
        ]);
        let auth_url = format!("{}?{query}", endpoints.google_authorize());

        let (view, done_notify, manual_tx, manual_rx, cancel_tx, cancel_rx) =
            new_browser_flow_handles(
                flow_id,
                spec,
                "browser",
                auth_url,
                "Continue with Google in your browser. If the browser is on another machine, paste the final redirect URL here.",
                &redirect_uri,
            );

        let client = self.client.clone();
        let profile_dir = self.profile_dir.clone();
        let view_bg = view.clone();
        let notify_bg = done_notify.clone();
        let task = tokio::spawn(async move {
            let result = async {
                let input = race_callback_or_manual(Some(cb_rx), manual_rx, cancel_rx).await?;
                server.close();
                set_exchanging(
                    &view_bg,
                    "Exchanging Google authorization code with DPoP...",
                )
                .await;
                let code = match input {
                    BrowserInput::Callback(cb) => cb.code,
                    BrowserInput::Manual(raw) => {
                        let parsed = parse_authorization_input(&raw);
                        if let Some(err) = parsed.error {
                            let desc = parsed.error_description.unwrap_or(err);
                            bail!("Google sign-in failed: {desc}");
                        }
                        ensure!(
                            parsed.state.as_deref() == Some(state.as_str()),
                            "Sign-in state mismatch"
                        );
                        parsed.code.context("Missing authorization code")?
                    }
                };
                exchange_google_code(
                    &client,
                    &endpoints,
                    &client_id,
                    &client_secret,
                    &code,
                    &pkce.verifier,
                    &redirect_uri,
                    &nonce,
                    &dpop_pair,
                    dpop_pkcs8,
                )
                .await
            }
            .await;
            finish_background_flow(&profile_dir, "google", &view_bg, &notify_bg, result).await;
        });

        Ok(ManagedFlow {
            created_at: Instant::now(),
            view,
            done_notify,
            action: FlowAction::Background {
                manual_tx: Some(manual_tx),
                cancel_tx,
                task,
            },
        })
    }
}

// ---------------------------------------------------------------------------
// Background flow helpers
// ---------------------------------------------------------------------------

enum BrowserInput {
    Callback(CallbackPayload),
    Manual(String),
}

async fn race_callback_or_manual(
    cb_rx: Option<oneshot::Receiver<Result<CallbackPayload>>>,
    manual_rx: oneshot::Receiver<String>,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<BrowserInput> {
    if *cancel_rx.borrow() {
        bail!("Login cancelled");
    }
    match cb_rx {
        Some(cb) => {
            tokio::select! {
                res = cb => {
                    let payload = res.context("OAuth callback server closed unexpectedly")??;
                    Ok(BrowserInput::Callback(payload))
                }
                res = manual_rx => {
                    let raw = res.context("Manual input channel closed")?;
                    Ok(BrowserInput::Manual(raw))
                }
                _ = wait_cancelled(&mut cancel_rx) => {
                    bail!("Login cancelled")
                }
            }
        }
        None => {
            tokio::select! {
                res = manual_rx => {
                    let raw = res.context("Manual input channel closed")?;
                    Ok(BrowserInput::Manual(raw))
                }
                _ = wait_cancelled(&mut cancel_rx) => {
                    bail!("Login cancelled")
                }
            }
        }
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    while !*cancel_rx.borrow() {
        if cancel_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn sleep_or_cancel(ms: u64, cancel_rx: &mut watch::Receiver<bool>) -> Result<()> {
    if *cancel_rx.borrow() {
        bail!("Login cancelled");
    }
    tokio::select! {
        _ = sleep(Duration::from_millis(ms)) => Ok(()),
        _ = wait_cancelled(cancel_rx) => bail!("Login cancelled"),
    }
}

fn initial_poll_interval_ms(interval_secs: i64, fast_test: bool) -> u64 {
    if fast_test {
        if interval_secs <= 0 {
            0
        } else {
            (interval_secs as u64).min(1) * 50
        }
    } else {
        let secs = if interval_secs > 0 {
            interval_secs as u64
        } else {
            5
        };
        (secs * 1000).max(1000)
    }
}

fn bump_slow_down_ms(current_ms: u64, server_interval_secs: Option<i64>, fast_test: bool) -> u64 {
    if fast_test {
        return (current_ms + 50).min(200);
    }
    if let Some(secs) = server_interval_secs.filter(|&s| s > 0) {
        ((secs as u64) * 1000).max(1000)
    } else {
        (current_ms + 5000).max(1000)
    }
}

type BrowserFlowHandles = (
    Arc<Mutex<AuthFlowView>>,
    Arc<Notify>,
    oneshot::Sender<String>,
    oneshot::Receiver<String>,
    watch::Sender<bool>,
    watch::Receiver<bool>,
);

fn new_browser_flow_handles(
    flow_id: &str,
    spec: &'static ProviderSpec,
    method: &str,
    auth_url: String,
    instructions: &str,
    placeholder: &str,
) -> BrowserFlowHandles {
    let view = AuthFlowView {
        flow_id: flow_id.to_owned(),
        provider: spec.id.to_owned(),
        provider_name: spec.name.to_owned(),
        method: method.to_owned(),
        phase: AuthFlowPhase::Browser,
        methods: vec![],
        auth_url: Some(auth_url),
        user_code: None,
        instructions: Some(instructions.to_owned()),
        prompt_label: Some("Redirect URL or code (optional)".into()),
        prompt_placeholder: Some(placeholder.to_owned()),
        secret_input: false,
        error: None,
        account: None,
        active_provider: None,
        available_providers: vec![],
    };
    let (manual_tx, manual_rx) = oneshot::channel();
    let (cancel_tx, cancel_rx) = watch::channel(false);
    (
        Arc::new(Mutex::new(view)),
        Arc::new(Notify::new()),
        manual_tx,
        manual_rx,
        cancel_tx,
        cancel_rx,
    )
}

type DeviceFlowHandles = (
    Arc<Mutex<AuthFlowView>>,
    Arc<Notify>,
    watch::Sender<bool>,
    watch::Receiver<bool>,
);

fn new_device_flow_handles(
    flow_id: &str,
    spec: &'static ProviderSpec,
    method: &str,
    verification_uri: String,
    user_code: String,
    instructions: &str,
) -> DeviceFlowHandles {
    let view = AuthFlowView {
        flow_id: flow_id.to_owned(),
        provider: spec.id.to_owned(),
        provider_name: spec.name.to_owned(),
        method: method.to_owned(),
        phase: AuthFlowPhase::DeviceCode,
        methods: vec![],
        auth_url: Some(verification_uri),
        user_code: Some(user_code),
        instructions: Some(instructions.to_owned()),
        prompt_label: None,
        prompt_placeholder: None,
        secret_input: false,
        error: None,
        account: None,
        active_provider: None,
        available_providers: vec![],
    };
    let (cancel_tx, cancel_rx) = watch::channel(false);
    (
        Arc::new(Mutex::new(view)),
        Arc::new(Notify::new()),
        cancel_tx,
        cancel_rx,
    )
}

async fn set_exchanging(view: &Arc<Mutex<AuthFlowView>>, message: &str) {
    let mut v = view.lock().await;
    v.phase = AuthFlowPhase::Exchanging;
    v.instructions = Some(message.to_owned());
}

async fn finish_background_flow(
    profile_dir: &Path,
    provider_id: &str,
    view: &Arc<Mutex<AuthFlowView>>,
    notify: &Arc<Notify>,
    result: Result<StoredCredential>,
) {
    match result {
        Ok(cred) => {
            let account = cred.account_hint();
            let saved = AuthStore::mutate(profile_dir, |map| {
                map.insert(provider_id.to_owned(), cred);
                Ok(())
            });
            let mut v = view.lock().await;
            match saved {
                Ok(()) => {
                    v.phase = AuthFlowPhase::Completed;
                    v.account = account;
                    v.error = None;
                    v.instructions = Some(format!("Signed in to {}.", v.provider_name));
                }
                Err(err) => {
                    v.phase = AuthFlowPhase::Failed;
                    v.error = Some(format!("Failed to save credentials: {err}"));
                }
            }
        }
        Err(err) => {
            let mut v = view.lock().await;
            v.phase = AuthFlowPhase::Failed;
            v.error = Some(err.to_string());
        }
    }
    notify.notify_waiters();
}

// ---------------------------------------------------------------------------
// Provider-specific token exchange, refresh, discovery & revocation
// ---------------------------------------------------------------------------

fn needs_refresh(cred: &StoredCredential, current_ms: i64, force_replace: Option<&str>) -> bool {
    match cred {
        StoredCredential::ApiKey { .. } => false,
        StoredCredential::Oauth {
            access,
            refresh,
            expires,
            ..
        } => {
            if refresh.is_empty() {
                return false;
            }
            current_ms.saturating_add(REFRESH_MARGIN_MS) >= *expires
                || force_replace.is_some_and(|rejected| rejected == access)
        }
    }
}

async fn exchange_anthropic_manual_input(
    client: &Client,
    endpoints: &OAuthEndpoints,
    verifier: &str,
    redirect_uri: &str,
    input: &str,
) -> Result<StoredCredential> {
    let parsed = parse_authorization_input(input);
    if let Some(err) = parsed.error {
        let desc = parsed.error_description.unwrap_or(err);
        bail!("Anthropic authorization failed: {desc}");
    }
    if let Some(state) = parsed.state.as_deref() {
        ensure!(state == verifier, "OAuth state mismatch");
    }
    let code = parsed.code.context("Missing authorization code")?;
    let state = parsed.state.unwrap_or_else(|| verifier.to_owned());
    exchange_anthropic_code(client, endpoints, &code, &state, verifier, redirect_uri).await
}

async fn exchange_anthropic_code(
    client: &Client,
    endpoints: &OAuthEndpoints,
    code: &str,
    state: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<StoredCredential> {
    let resp = client
        .post(endpoints.anthropic_token())
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .json(&json!({
            "grant_type": "authorization_code",
            "client_id": ANTHROPIC_CLIENT_ID,
            "code": code,
            "state": state,
            "redirect_uri": redirect_uri,
            "code_verifier": verifier,
        }))
        .send()
        .await
        .context("Anthropic token exchange request failed")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        bail!("Anthropic token exchange failed ({status}): {text}");
    }
    let data: Value = resp
        .json()
        .await
        .context("Anthropic token exchange returned invalid JSON")?;
    parse_standard_oauth_token(&data, None)
}

async fn exchange_codex_code(
    client: &Client,
    endpoints: &OAuthEndpoints,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<StoredCredential> {
    let form = form_encode(&[
        ("grant_type", "authorization_code"),
        ("client_id", CODEX_CLIENT_ID),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", redirect_uri),
    ]);
    let resp = client
        .post(endpoints.codex_token())
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .body(form)
        .send()
        .await
        .context("OpenAI Codex token exchange failed")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        bail!("OpenAI Codex token exchange failed ({status}): {text}");
    }
    let data: Value = resp.json().await?;
    codex_credential_from_token(&data, None)
}

fn codex_credential_from_token(
    data: &Value,
    prev_refresh: Option<&str>,
) -> Result<StoredCredential> {
    let access = required_str(data, "access_token")?;
    let refresh = data["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| prev_refresh.map(str::to_owned))
        .context("OpenAI Codex token response missing refresh_token")?;
    let expires_in = data["expires_in"]
        .as_i64()
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_TOKEN_TTL_SECS);
    let account_id = extract_openai_account_id(&access)
        .context("Failed to extract chatgpt_account_id from OpenAI Codex access token")?;
    let email = extract_jwt_email(&access)
        .or_else(|| data["id_token"].as_str().and_then(extract_jwt_email));
    Ok(StoredCredential::Oauth {
        access,
        refresh,
        expires: now_ms() + expires_in * 1000,
        account_id: Some(account_id),
        email,
        client_id: Some(CODEX_CLIENT_ID.to_owned()),
        enterprise_domain: None,
        issuer: None,
        base_url: None,
        dpop_key: None,
        dpop_nonce: None,
        available_models: vec![],
    })
}

async fn exchange_openai_direct_code(
    client: &Client,
    endpoints: &OAuthEndpoints,
    code: &str,
    verifier: &str,
    client_id: &str,
    redirect_uri: &str,
) -> Result<StoredCredential> {
    let form = form_encode(&[
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", redirect_uri),
        ("resource", OPENAI_RESOURCE),
    ]);
    let resp = client
        .post(endpoints.openai_token())
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .body(form)
        .send()
        .await
        .context("OpenAI token exchange failed")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        bail!("OpenAI token exchange failed ({status}): {text}");
    }
    let data: Value = resp.json().await?;
    let id_token = required_str(&data, "id_token")?;
    let email = extract_jwt_email(&id_token);
    openai_direct_credential_from_token(&data, client_id, email)
}

fn openai_direct_credential_from_token(
    data: &Value,
    client_id: &str,
    email: Option<String>,
) -> Result<StoredCredential> {
    let access = required_str(data, "access_token")?;
    let refresh = required_str(data, "refresh_token")?;
    let scope = required_str(data, "scope")?;
    ensure!(
        scope
            .split_ascii_whitespace()
            .any(|s| s == OPENAI_DIRECT_SCOPE),
        "OpenAI OAuth grant did not include {OPENAI_DIRECT_SCOPE}"
    );
    let expires_in = data["expires_in"]
        .as_i64()
        .filter(|&n| n > 0)
        .context("OpenAI OAuth token response has invalid expires_in")?;
    Ok(StoredCredential::Oauth {
        access,
        refresh,
        expires: now_ms() + expires_in * 1000,
        account_id: None,
        email,
        client_id: Some(client_id.to_owned()),
        enterprise_domain: None,
        issuer: None,
        base_url: None,
        dpop_key: None,
        dpop_nonce: None,
        available_models: vec![],
    })
}

async fn exchange_copilot_session(
    client: &Client,
    endpoints: &OAuthEndpoints,
    github_token: &str,
    enterprise_domain: Option<&str>,
    enable_policies: bool,
) -> Result<StoredCredential> {
    let domain = enterprise_domain.unwrap_or("github.com");
    let resp = client
        .get(endpoints.copilot_token(domain))
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {github_token}"))
        .header(USER_AGENT, COPILOT_USER_AGENT)
        .header("editor-version", COPILOT_EDITOR_VERSION)
        .header("editor-plugin-version", COPILOT_PLUGIN_VERSION)
        .header("copilot-integration-id", COPILOT_INTEGRATION_ID)
        .send()
        .await
        .context("GitHub Copilot session token exchange failed")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        bail!("GitHub Copilot token exchange failed ({status}): {text}");
    }
    let data: Value = resp.json().await?;
    let token = required_str(&data, "token")?;
    let expires_at = data["expires_at"]
        .as_i64()
        .context("GitHub Copilot token response missing expires_at")?;
    let derived_base = copilot_base_url_from_token(&token, enterprise_domain);
    let models_base = endpoints.copilot_models_base(&derived_base);
    let allow_policy_fallback =
        derived_base == "https://api.individual.githubcopilot.com" || endpoints.test_base.is_some();

    let mut available_models = Vec::new();
    if let Ok(models_resp) = client
        .get(format!("{models_base}/models"))
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header(USER_AGENT, COPILOT_USER_AGENT)
        .header("editor-version", COPILOT_EDITOR_VERSION)
        .header("editor-plugin-version", COPILOT_PLUGIN_VERSION)
        .header("copilot-integration-id", COPILOT_INTEGRATION_ID)
        .header("x-github-api-version", COPILOT_API_VERSION)
        .send()
        .await
        && models_resp.status().is_success()
        && let Ok(models_json) = models_resp.json::<Value>().await
        && let Ok(parsed) = parse_copilot_models_response(&models_json, allow_policy_fallback)
    {
        available_models = parsed.available_model_ids;
        if enable_policies {
            for model_id in parsed.policy_model_ids {
                if let Ok(pol_resp) = client
                    .post(format!("{models_base}/models/{model_id}/policy"))
                    .header(CONTENT_TYPE, "application/json")
                    .header(AUTHORIZATION, format!("Bearer {token}"))
                    .header(USER_AGENT, COPILOT_USER_AGENT)
                    .header("editor-version", COPILOT_EDITOR_VERSION)
                    .header("editor-plugin-version", COPILOT_PLUGIN_VERSION)
                    .header("copilot-integration-id", COPILOT_INTEGRATION_ID)
                    .header("openai-intent", "chat-policy")
                    .header("x-interaction-type", "chat-policy")
                    .json(&json!({ "state": "enabled" }))
                    .send()
                    .await
                    && pol_resp.status().is_success()
                    && !available_models.contains(&model_id)
                {
                    available_models.push(model_id);
                }
            }
        }
    }

    Ok(StoredCredential::Oauth {
        access: token,
        refresh: github_token.to_owned(),
        expires: expires_at * 1000,
        account_id: None,
        email: None,
        client_id: Some(COPILOT_CLIENT_ID.to_owned()),
        enterprise_domain: enterprise_domain.map(str::to_owned),
        issuer: None,
        base_url: Some(derived_base),
        dpop_key: None,
        dpop_nonce: None,
        available_models,
    })
}

async fn mint_meta_api_key(
    client: &Client,
    endpoints: &OAuthEndpoints,
    identity_token: &str,
) -> Result<StoredCredential> {
    let resp = client
        .post(endpoints.meta_mint())
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {identity_token}"))
        .header(CONTENT_TYPE, "application/json")
        .header("x-api-version", "1.0.0")
        .body("{}")
        .send()
        .await
        .context("Meta API key mint request failed")?;
    let status = resp.status();
    let data: Value = resp.json().await.unwrap_or(Value::Null);
    if status.as_u16() == 401 || status.as_u16() == 403 {
        bail!("Meta session expired ({status}). Sign in again.");
    }
    if !status.is_success() {
        bail!("Meta API key mint failed ({status}): {data}");
    }
    let api_key = required_str(&data, "api_key")?;
    Ok(StoredCredential::Oauth {
        access: api_key,
        refresh: identity_token.to_owned(),
        expires: now_ms() + META_KEY_LIFETIME_MS,
        account_id: None,
        email: None,
        client_id: Some(META_CLIENT_ID.to_owned()),
        enterprise_domain: None,
        issuer: None,
        base_url: None,
        dpop_key: None,
        dpop_nonce: None,
        available_models: vec![],
    })
}

struct OidcMetadata {
    device_authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: Option<String>,
}

async fn discover_oidc(
    client: &Client,
    issuer: &str,
    allow_loopback_http: bool,
) -> Result<OidcMetadata> {
    let url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let resp = client
        .get(&url)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .with_context(|| format!("OIDC discovery failed for {issuer}"))?;
    if !resp.status().is_success() {
        bail!("OIDC discovery failed ({}) for {issuer}", resp.status());
    }
    let json: Value = resp.json().await.context("invalid OIDC discovery JSON")?;
    let discovered_issuer = required_str(&json, "issuer")?;
    ensure!(
        discovered_issuer.trim_end_matches('/') == issuer.trim_end_matches('/'),
        "OIDC discovery issuer mismatch"
    );
    let device_authorization_endpoint = trusted_auth_url(
        &required_str(&json, "device_authorization_endpoint")?,
        allow_loopback_http,
    )?;
    let token_endpoint =
        trusted_auth_url(&required_str(&json, "token_endpoint")?, allow_loopback_http)?;
    let revocation_endpoint = match json["revocation_endpoint"].as_str() {
        Some(raw) if !raw.is_empty() => Some(trusted_auth_url(raw, allow_loopback_http)?),
        _ => None,
    };
    Ok(OidcMetadata {
        device_authorization_endpoint,
        token_endpoint,
        revocation_endpoint,
    })
}

#[allow(clippy::too_many_arguments)]
async fn exchange_google_code(
    client: &Client,
    endpoints: &OAuthEndpoints,
    client_id: &str,
    client_secret: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    expected_nonce: &str,
    dpop_pair: &DpopKeyPair,
    dpop_pkcs8: String,
) -> Result<StoredCredential> {
    let token_url = endpoints.google_token();
    // Google requires jti = base64url(sha256(authorization_code)) on code exchange.
    let jti = sha256_base64url(code.as_bytes());
    let proof = dpop_pair.sign_proof("POST", &token_url, &jti, now_secs(), None)?;
    let form = form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id),
        ("client_secret", client_secret),
    ]);
    let resp = client
        .post(&token_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .header("DPoP", proof)
        .body(form)
        .send()
        .await
        .context("Google token exchange request failed")?;
    let status = resp.status();
    let data: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        bail!(
            "Google sign-in failed ({status}): {} {}",
            data["error"].as_str().unwrap_or_default(),
            data["error_description"].as_str().unwrap_or_default()
        );
    }
    let scope = data["scope"].as_str().unwrap_or_default();
    ensure!(
        scope
            .split_ascii_whitespace()
            .any(|s| s == GOOGLE_QUOTA_SCOPE),
        "Google did not grant access to the Google AI Plan scope"
    );
    let id_token = required_str(&data, "id_token")?;
    let (sub, email) = validate_google_id_token(&id_token, client_id, expected_nonce)?;
    let access = required_str(&data, "access_token")?;
    let refresh = required_str(&data, "refresh_token")?;
    let expires_in = data["expires_in"]
        .as_i64()
        .filter(|&n| n > 0)
        .unwrap_or(3599);

    Ok(StoredCredential::Oauth {
        access,
        refresh,
        expires: now_ms() + expires_in * 1000,
        account_id: Some(sub),
        email,
        client_id: Some(client_id.to_owned()),
        enterprise_domain: None,
        issuer: None,
        base_url: None,
        dpop_key: Some(dpop_pkcs8),
        dpop_nonce: None,
        available_models: vec![],
    })
}

fn validate_google_id_token(
    id_token: &str,
    expected_client_id: &str,
    expected_nonce: &str,
) -> Result<(String, Option<String>)> {
    let claims = decode_jwt_payload(id_token).context("Google returned an invalid ID token")?;
    let iss = claims["iss"].as_str().unwrap_or_default();
    ensure!(
        iss == "https://accounts.google.com" || iss == "accounts.google.com",
        "Google ID token issuer mismatch"
    );
    ensure!(
        claims["aud"].as_str() == Some(expected_client_id),
        "Google ID token audience mismatch"
    );
    ensure!(
        claims["nonce"].as_str() == Some(expected_nonce),
        "Google ID token nonce mismatch"
    );
    let exp = claims["exp"]
        .as_i64()
        .context("Google ID token missing exp")?;
    ensure!(exp + 60 > now_secs(), "Google ID token expired");
    let sub = required_str(&claims, "sub")?;
    let email = claims["email"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok((sub, email))
}

fn has_nonempty_env(name: &str) -> bool {
    env::var(name).ok().is_some_and(|v| !v.trim().is_empty())
}

fn resolve_stored_custom_provider_id(profile_dir: &Path, input: &str) -> Result<Option<String>> {
    let needle = input.trim();
    if needle.is_empty() {
        return Ok(None);
    }
    let stored = AuthStore::read(profile_dir)?;
    Ok(stored
        .keys()
        .find(|id| id.eq_ignore_ascii_case(needle))
        .cloned())
}

fn begin_api_key_flow(
    flow_id: &str,
    provider_id: &str,
    provider_name: &str,
    key_label: &str,
    domain: Option<&str>,
) -> ManagedFlow {
    let view = AuthFlowView {
        flow_id: flow_id.to_owned(),
        provider: provider_id.to_owned(),
        provider_name: provider_name.to_owned(),
        method: "api_key".into(),
        phase: AuthFlowPhase::PromptSecret,
        methods: vec![],
        auth_url: None,
        user_code: None,
        instructions: Some(format!("Paste your {key_label}:")),
        prompt_label: Some(key_label.to_owned()),
        prompt_placeholder: Some("Paste API key".into()),
        secret_input: true,
        error: None,
        account: None,
        active_provider: None,
        available_providers: vec![],
    };
    ManagedFlow {
        created_at: Instant::now(),
        view: Arc::new(Mutex::new(view)),
        done_notify: Arc::new(Notify::new()),
        action: FlowAction::ApiKey {
            provider_id: provider_id.to_owned(),
            step: ApiKeyStep::Secret,
            key: None,
            env: BTreeMap::new(),
            domain: domain.map(str::to_owned),
        },
    }
}

async fn logout_inner(
    profile_dir: &Path,
    client: &Client,
    endpoints: &OAuthEndpoints,
    provider: &str,
) -> Result<(String, bool, bool)> {
    let canonical = if let Some(spec) = resolve_provider(provider) {
        spec.id.to_owned()
    } else if let Some(custom_id) = resolve_stored_custom_provider_id(profile_dir, provider)? {
        custom_id
    } else {
        bail!("unknown auth provider: {provider}");
    };
    let removed_cred = AuthStore::mutate(profile_dir, |map| Ok(map.remove(&canonical)))?;
    let Some(cred) = removed_cred else {
        return Ok((canonical, false, false));
    };
    let revoked = match cred {
        StoredCredential::Oauth {
            refresh,
            client_id,
            issuer,
            ..
        } if !refresh.is_empty() => {
            revoke_remote_token(
                client,
                endpoints,
                &canonical,
                &refresh,
                client_id.as_deref(),
                issuer.as_deref(),
            )
            .await
        }
        _ => false,
    };
    Ok((canonical, true, revoked))
}

async fn ensure_fresh_credential_inner(
    profile_dir: &Path,
    client: &Client,
    endpoints: &OAuthEndpoints,
    provider_id: &str,
    force_replace: Option<&str>,
    google_secret_override: Option<&str>,
) -> Result<Option<StoredCredential>> {
    let canonical = resolve_provider(provider_id)
        .map(|s| s.id)
        .unwrap_or(provider_id);

    let creds = AuthStore::read(profile_dir)?;
    let Some(current) = creds.get(canonical).cloned() else {
        return Ok(None);
    };
    if !needs_refresh(&current, now_ms(), force_replace) {
        return Ok(Some(current));
    }

    let lock = refresh_lock_for(profile_dir, canonical);
    let _guard = lock.lock().await;

    let creds = AuthStore::read(profile_dir)?;
    let Some(current) = creds.get(canonical).cloned() else {
        return Ok(None);
    };
    if !needs_refresh(&current, now_ms(), force_replace) {
        return Ok(Some(current));
    }

    let old_access = match &current {
        StoredCredential::Oauth { access, .. } => access.clone(),
        StoredCredential::ApiKey { .. } => return Ok(Some(current)),
    };

    let refreshed = refresh_oauth_credential(
        client,
        endpoints,
        canonical,
        &current,
        google_secret_override,
    )
    .await?;

    let final_cred = AuthStore::mutate(profile_dir, |map| {
        if let Some(existing) = map.get(canonical)
            && let StoredCredential::Oauth {
                access, expires, ..
            } = existing
            && access != &old_access
            && now_ms() + REFRESH_MARGIN_MS < *expires
        {
            return Ok(existing.clone());
        }
        map.insert(canonical.to_owned(), refreshed.clone());
        Ok(refreshed.clone())
    })?;

    Ok(Some(final_cred))
}

fn is_transient_reqwest_error(err: &reqwest::Error) -> bool {
    if err.is_builder() || err.is_redirect() {
        return false;
    }
    err.is_connect() || err.is_timeout() || err.is_body() || err.is_request()
}

fn is_transient_oauth_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 500..=599)
}

/// Returns true when an OAuth credential refresh failed due to a transient
/// network/TLS/server error rather than revoked or missing credentials.
pub(crate) fn is_transient_refresh_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>()
            && is_transient_reqwest_error(req_err)
        {
            return true;
        }
    }
    let lower = format!("{err:#}").to_ascii_lowercase();
    if lower.contains("invalid_grant")
        || lower.contains("unauthorized_client")
        || lower.contains("missing dpop key")
        || lower.contains("missing client_id")
        || lower.contains("client_secret")
        || lower.contains("no longer valid")
    {
        return false;
    }
    lower.contains("unexpected eof")
        || lower.contains("connection reset")
        || lower.contains("timed out")
        || lower.contains("(408")
        || lower.contains("(429")
        || lower.contains("(500")
        || lower.contains("(502")
        || lower.contains("(503")
        || lower.contains("(504")
}

async fn send_oauth_with_retry<F>(
    mut build: F,
    context_label: &'static str,
) -> Result<reqwest::Response>
where
    F: FnMut() -> Result<reqwest::RequestBuilder>,
{
    let mut last_err: Option<anyhow::Error> = None;
    for next_delay_ms in OAUTH_RETRY_DELAYS_MS
        .iter()
        .copied()
        .map(Some)
        .chain(std::iter::once(None))
    {
        let req = build()?;
        match req.send().await {
            Ok(resp) => {
                if is_transient_oauth_status(resp.status())
                    && let Some(delay_ms) = next_delay_ms
                {
                    sleep(Duration::from_millis(delay_ms)).await;
                    continue;
                }
                return Ok(resp);
            }
            Err(err) => {
                let retryable = is_transient_reqwest_error(&err);
                last_err = Some(anyhow::Error::new(err).context(context_label));
                if retryable && let Some(delay_ms) = next_delay_ms {
                    sleep(Duration::from_millis(delay_ms)).await;
                    continue;
                }
                break;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("{context_label}")))
}

async fn refresh_oauth_credential(
    client: &Client,
    endpoints: &OAuthEndpoints,
    provider_id: &str,
    cred: &StoredCredential,
    google_secret_override: Option<&str>,
) -> Result<StoredCredential> {
    let StoredCredential::Oauth {
        refresh,
        account_id,
        email,
        client_id,
        enterprise_domain,
        issuer,
        dpop_key,
        dpop_nonce,
        ..
    } = cred
    else {
        return Ok(cred.clone());
    };

    match provider_id {
        "anthropic" => {
            let url = endpoints.anthropic_token();
            let body = json!({
                "grant_type": "refresh_token",
                "client_id": ANTHROPIC_CLIENT_ID,
                "refresh_token": refresh,
            });
            let resp = send_oauth_with_retry(
                || {
                    Ok(client
                        .post(&url)
                        .header(CONTENT_TYPE, "application/json")
                        .header(ACCEPT, "application/json")
                        .json(&body))
                },
                "Anthropic token refresh failed",
            )
            .await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                bail!("Anthropic token refresh failed ({status}): {text}");
            }
            let data: Value = resp.json().await?;
            parse_standard_oauth_token(&data, Some(refresh))
        }
        "openai-codex" => {
            let url = endpoints.codex_token();
            let form = form_encode(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("client_id", CODEX_CLIENT_ID),
            ]);
            let resp = send_oauth_with_retry(
                || {
                    Ok(client
                        .post(&url)
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .header(ACCEPT, "application/json")
                        .body(form.clone()))
                },
                "OpenAI Codex token refresh failed",
            )
            .await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                bail!("OpenAI Codex token refresh failed ({status}): {text}");
            }
            let data: Value = resp.json().await?;
            let mut next = codex_credential_from_token(&data, Some(refresh))?;
            if let StoredCredential::Oauth {
                email: ref mut next_email,
                ..
            } = next
                && next_email.is_none()
            {
                *next_email = email.clone();
            }
            Ok(next)
        }
        "openai" => {
            let cid = client_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .context("Stored OpenAI OAuth credential missing client_id; sign in again")?;
            let url = endpoints.openai_token();
            let form = form_encode(&[
                ("grant_type", "refresh_token"),
                ("client_id", cid),
                ("refresh_token", refresh),
                ("resource", OPENAI_RESOURCE),
            ]);
            let resp = send_oauth_with_retry(
                || {
                    Ok(client
                        .post(&url)
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .header(ACCEPT, "application/json")
                        .body(form.clone()))
                },
                "OpenAI token refresh failed",
            )
            .await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                bail!("OpenAI token refresh failed ({status}): {text}");
            }
            let data: Value = resp.json().await?;
            openai_direct_credential_from_token(&data, cid, email.clone())
        }
        "github-copilot" => {
            exchange_copilot_session(
                client,
                endpoints,
                refresh,
                enterprise_domain.as_deref(),
                false,
            )
            .await
        }
        "kimi-coding" => {
            let url = endpoints.kimi_token();
            let form = form_encode(&[
                ("client_id", KIMI_CLIENT_ID),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
            ]);
            let resp = send_oauth_with_retry(
                || {
                    Ok(client
                        .post(&url)
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .header(ACCEPT, "application/json")
                        .body(form.clone()))
                },
                "Kimi Code token refresh failed",
            )
            .await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                bail!("Kimi Code token refresh failed ({status}): {text}");
            }
            let data: Value = resp.json().await?;
            parse_standard_oauth_token(&data, Some(refresh))
        }
        "xai" => {
            let url = endpoints.xai_token();
            let form = form_encode(&[
                ("grant_type", "refresh_token"),
                ("client_id", XAI_CLIENT_ID),
                ("refresh_token", refresh),
            ]);
            let resp = send_oauth_with_retry(
                || {
                    Ok(client
                        .post(&url)
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .header(ACCEPT, "application/json")
                        .body(form.clone()))
                },
                "xAI token refresh failed",
            )
            .await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                bail!("xAI token refresh failed ({status}): {text}");
            }
            let data: Value = resp.json().await?;
            parse_standard_oauth_token(&data, Some(refresh))
        }
        "openrouter" => Ok(cred.clone()),
        "meta" => mint_meta_api_key(client, endpoints, refresh).await,
        "vercel-gateway" => {
            let iss = endpoints.vercel_issuer(issuer.as_deref());
            let meta = discover_oidc(client, &iss, endpoints.allow_loopback_http()).await?;
            let cid = client_id.as_deref().unwrap_or(VERCEL_CLIENT_ID);
            let form = form_encode(&[
                ("client_id", cid),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
            ]);
            let resp = send_oauth_with_retry(
                || {
                    Ok(client
                        .post(&meta.token_endpoint)
                        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .header(ACCEPT, "application/json")
                        .body(form.clone()))
                },
                "Vercel token refresh failed",
            )
            .await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                bail!("Vercel token refresh failed ({status}): {text}");
            }
            let data: Value = resp.json().await?;
            let mut next = parse_standard_oauth_token(&data, Some(refresh))?;
            if let StoredCredential::Oauth {
                issuer: ref mut next_iss,
                client_id: ref mut next_cid,
                account_id: ref mut next_acct,
                ..
            } = next
            {
                *next_iss = Some(iss);
                *next_cid = Some(cid.to_owned());
                *next_acct = data["id_token"]
                    .as_str()
                    .and_then(extract_jwt_sub)
                    .or_else(|| account_id.clone());
            }
            Ok(next)
        }
        "google" => {
            let key_b64 = dpop_key
                .as_deref()
                .context("Stored Google OAuth credential missing DPoP key; sign in again")?;
            let dpop_pair = DpopKeyPair::from_pkcs8_b64(key_b64)?;
            let cid = client_id
                .as_deref()
                .map(str::to_owned)
                .unwrap_or_else(google_client_id);
            let csecret = google_secret_override
                .map(str::to_owned)
                .or_else(|| google_client_secret_for(&cid))
                .context("Set XH_GOOGLE_OAUTH_CLIENT_SECRET to refresh custom Google OAuth client tokens")?;
            let token_url = endpoints.google_token();

            let mut current_nonce = dpop_nonce.clone();
            let mut iat_override: Option<i64> = None;

            for attempt in 0..=2 {
                let form = form_encode(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh),
                    ("client_id", &cid),
                    ("client_secret", &csecret),
                ]);
                let nonce_for_attempt = current_nonce.clone();
                let resp = send_oauth_with_retry(
                    || {
                        let jti = random_base64url(24)?;
                        let iat = iat_override.unwrap_or_else(now_secs);
                        let proof = dpop_pair.sign_proof(
                            "POST",
                            &token_url,
                            &jti,
                            iat,
                            nonce_for_attempt.as_deref(),
                        )?;
                        Ok(client
                            .post(&token_url)
                            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                            .header(ACCEPT, "application/json")
                            .header("DPoP", proof)
                            .body(form.clone()))
                    },
                    "Google token refresh request failed",
                )
                .await?;
                let status = resp.status();
                let resp_nonce = resp
                    .headers()
                    .get("dpop-nonce")
                    .and_then(|v| v.to_str().ok())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let server_date_s = resp
                    .headers()
                    .get("date")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_http_date_unix);
                let data: Value = resp.json().await.unwrap_or(Value::Null);

                if status.is_success() {
                    let access = required_str(&data, "access_token")?;
                    let next_refresh = data["refresh_token"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| refresh.clone());
                    let expires_in = data["expires_in"]
                        .as_i64()
                        .filter(|&n| n > 0)
                        .unwrap_or(3599);
                    return Ok(StoredCredential::Oauth {
                        access,
                        refresh: next_refresh,
                        expires: now_ms() + expires_in * 1000,
                        account_id: account_id.clone(),
                        email: email.clone(),
                        client_id: Some(cid),
                        enterprise_domain: None,
                        issuer: None,
                        base_url: None,
                        dpop_key: Some(key_b64.to_owned()),
                        dpop_nonce: resp_nonce.or(current_nonce),
                        available_models: vec![],
                    });
                }

                let err_code = data["error"].as_str().unwrap_or_default();
                if attempt < 2
                    && err_code == "use_dpop_nonce"
                    && let Some(new_nonce) = resp_nonce
                    && current_nonce.as_deref() != Some(new_nonce.as_str())
                {
                    current_nonce = Some(new_nonce);
                    continue;
                }
                if attempt < 2
                    && err_code == "invalid_dpop_proof"
                    && iat_override.is_none()
                    && let Some(server_s) = server_date_s
                {
                    iat_override = Some(server_s);
                    continue;
                }
                if err_code == "invalid_grant" || err_code == "unauthorized_client" {
                    bail!("Google sign-in is no longer valid ({err_code}). Sign in again.");
                }
                bail!(
                    "Google token refresh failed ({status}): {err_code} {}",
                    data["error_description"].as_str().unwrap_or_default()
                );
            }
            bail!("Google token refresh failed after DPoP retries");
        }
        _ => bail!("OAuth refresh not supported for provider {provider_id}"),
    }
}

async fn revoke_remote_token(
    client: &Client,
    endpoints: &OAuthEndpoints,
    provider_id: &str,
    refresh_token: &str,
    client_id: Option<&str>,
    issuer: Option<&str>,
) -> bool {
    let (url, form) = match provider_id {
        "google" => (
            endpoints.google_revoke(),
            form_encode(&[("token", refresh_token)]),
        ),
        "xai" => (
            endpoints.xai_revoke(),
            form_encode(&[("client_id", XAI_CLIENT_ID), ("token", refresh_token)]),
        ),
        "openai-codex" => (
            endpoints.codex_revoke(),
            form_encode(&[
                ("client_id", CODEX_CLIENT_ID),
                ("token", refresh_token),
                ("token_type_hint", "refresh_token"),
            ]),
        ),
        "vercel-gateway" => {
            let iss = endpoints.vercel_issuer(issuer);
            let Ok(meta) = discover_oidc(client, &iss, endpoints.allow_loopback_http()).await
            else {
                return false;
            };
            let Some(revoke_url) = meta.revocation_endpoint else {
                return false;
            };
            let cid = client_id.unwrap_or(VERCEL_CLIENT_ID);
            (
                revoke_url,
                form_encode(&[
                    ("client_id", cid),
                    ("token", refresh_token),
                    ("token_type_hint", "refresh_token"),
                ]),
            )
        }
        _ => return false,
    };

    client
        .post(&url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ACCEPT, "application/json")
        .body(form)
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

fn parse_standard_oauth_token(
    data: &Value,
    prev_refresh: Option<&str>,
) -> Result<StoredCredential> {
    let access = required_str(data, "access_token")?;
    let refresh = data["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| prev_refresh.map(str::to_owned))
        .context("OAuth token response missing refresh_token")?;
    let expires_in = data["expires_in"]
        .as_i64()
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_TOKEN_TTL_SECS);
    let email = data["id_token"]
        .as_str()
        .and_then(extract_jwt_email)
        .or_else(|| extract_jwt_email(&access));
    let account_id = data["id_token"].as_str().and_then(extract_jwt_sub);
    Ok(StoredCredential::Oauth {
        access,
        refresh,
        expires: now_ms() + expires_in * 1000,
        account_id,
        email,
        client_id: None,
        enterprise_domain: None,
        issuer: None,
        base_url: None,
        dpop_key: None,
        dpop_nonce: None,
        available_models: vec![],
    })
}

fn required_str(obj: &Value, field: &str) -> Result<String> {
    obj.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("OAuth response missing required field '{field}'"))
}

fn parse_flexible_number(val: &Value) -> Option<i64> {
    val.as_i64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

// ---------------------------------------------------------------------------
// Comprehensive unit tests with a local loopback mock OAuth server
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::dpop::verify_proof;
    use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine as _};
    use reqwest::Url;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_jwt(payload: Value) -> String {
        let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let body = BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        format!("{header}.{body}.signature")
    }

    struct MockRequest {
        _method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl MockResponse {
        fn json(status: u16, value: Value) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: value.to_string(),
            }
        }
    }

    async fn spawn_mock_server<F>(handler: F) -> (String, JoinHandle<()>)
    where
        F: Fn(MockRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = header_text.lines();
                    let req_line = lines.next().unwrap_or_default();
                    let mut req_parts = req_line.split_ascii_whitespace();
                    let method = req_parts.next().unwrap_or_default().to_owned();
                    let path = req_parts.next().unwrap_or_default().to_owned();
                    let mut headers = HashMap::new();
                    let mut content_length = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vv = v.trim().to_owned();
                            if kl == "content-length" {
                                content_length = vv.parse().unwrap_or(0);
                            }
                            headers.insert(kl, vv);
                        }
                    }
                    while buf.len() < header_end + content_length {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(
                        &buf[header_end..(header_end + content_length).min(buf.len())],
                    )
                    .to_string();
                    let resp = handler(MockRequest {
                        _method: method,
                        path,
                        headers,
                        body,
                    });
                    let reason = match resp.status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let mut raw = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp.status,
                        resp.body.len()
                    );
                    for (k, v) in resp.headers {
                        raw.push_str(&format!("{k}: {v}\r\n"));
                    }
                    raw.push_str("\r\n");
                    raw.push_str(&resp.body);
                    let _ = stream.write_all(raw.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    async fn poll_until_done(mgr: &AuthManager, flow_id: &str) -> AuthFlowView {
        for _ in 0..100 {
            let view = mgr.poll(flow_id).await.unwrap();
            if matches!(view.phase, AuthFlowPhase::Completed | AuthFlowPhase::Failed) {
                return view;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("auth flow {flow_id} did not finish in time");
    }

    #[tokio::test]
    async fn api_key_choose_method_and_cancel_flow() {
        let temp = tempfile::tempdir().unwrap();
        let mgr = AuthManager::new(temp.path().to_path_buf());

        let view = mgr.start("claude", None, None).await.unwrap();
        assert_eq!(view.provider, "anthropic");
        assert_eq!(view.phase, AuthFlowPhase::ChooseMethod);
        assert_eq!(view.methods.len(), 3);

        let view = mgr.input(&view.flow_id, "api_key").await.unwrap();
        assert_eq!(view.phase, AuthFlowPhase::PromptSecret);
        assert!(view.secret_input);

        let view = mgr
            .input(&view.flow_id, "sk-ant-test-key-123")
            .await
            .unwrap();
        assert_eq!(view.phase, AuthFlowPhase::Completed);

        let stored = AuthStore::read(temp.path()).unwrap();
        assert_eq!(
            stored.get("anthropic"),
            Some(&StoredCredential::ApiKey {
                key: "sk-ant-test-key-123".into(),
                env: BTreeMap::new(),
            })
        );

        let reply = mgr
            .status(
                Some("anthropic".into()),
                vec!["anthropic".into()],
                &BTreeSet::new(),
            )
            .unwrap();
        let AuthReply::Status { providers, .. } = reply else {
            panic!("expected Status");
        };
        let ant = providers.iter().find(|p| p.id == "anthropic").unwrap();
        assert!(ant.signed_in);
        assert_eq!(ant.credential_kind.as_deref(), Some("api_key"));
        assert_eq!(ant.account, None);

        let f2 = mgr
            .start("anthropic", Some("copy_code"), None)
            .await
            .unwrap();
        assert_eq!(f2.phase, AuthFlowPhase::Browser);
        let cancelled = mgr.cancel(&f2.flow_id).await.unwrap();
        assert_eq!(
            cancelled,
            AuthReply::Cancelled {
                flow_id: f2.flow_id.clone()
            }
        );
        assert!(mgr.poll(&f2.flow_id).await.is_err());
    }

    #[tokio::test]
    async fn browser_loopback_callback_manual_redirect_and_copy_code_flows() {
        let (base, server) = spawn_mock_server(move |req| match req.path.as_str() {
            "/anthropic/token" => {
                let body: Value = serde_json::from_str(&req.body).unwrap();
                assert_eq!(body["grant_type"], "authorization_code");
                let code = body["code"].as_str().unwrap();
                MockResponse::json(
                    200,
                    json!({
                        "access_token": format!("ant-access-{code}"),
                        "refresh_token": format!("ant-refresh-{code}"),
                        "expires_in": 3600
                    }),
                )
            }
            "/openai-codex/token" => {
                let jwt = make_jwt(json!({
                    "email": "codex-user@example.com",
                    "https://api.openai.com/auth": { "chatgpt_account_id": "acct_codex_99" }
                }));
                MockResponse::json(
                    200,
                    json!({
                        "access_token": jwt,
                        "refresh_token": "codex-refresh-99",
                        "expires_in": 3600
                    }),
                )
            }
            _ => MockResponse::json(404, json!({"error": "not_found"})),
        })
        .await;

        let temp = tempfile::tempdir().unwrap();
        let mgr = AuthManager::with_test_base(temp.path().to_path_buf(), base);
        let http = Client::new();

        // 1. Anthropic browser flow completed via real loopback HTTP callback
        let ant_browser = mgr.start("anthropic", Some("browser"), None).await.unwrap();
        assert_eq!(ant_browser.phase, AuthFlowPhase::Browser);
        let auth_url = Url::parse(ant_browser.auth_url.as_deref().unwrap()).unwrap();
        let mut redirect_uri = String::new();
        let mut state = String::new();
        for (k, v) in auth_url.query_pairs() {
            if k == "redirect_uri" {
                redirect_uri = v.into_owned();
            } else if k == "state" {
                state = v.into_owned();
            }
        }
        let cb_url = format!("{redirect_uri}?code=cb-code-1&state={state}");
        let cb_resp = http.get(&cb_url).send().await.unwrap();
        assert_eq!(cb_resp.status(), 200);
        let finished = poll_until_done(&mgr, &ant_browser.flow_id).await;
        assert_eq!(finished.phase, AuthFlowPhase::Completed, "{finished:?}");
        let creds = AuthStore::read(temp.path()).unwrap();
        assert!(matches!(
            creds.get("anthropic"),
            Some(StoredCredential::Oauth { access, .. }) if access == "ant-access-cb-code-1"
        ));

        // 2. Anthropic copy_code flow with `code#state`
        let ant_copy = mgr
            .start("anthropic", Some("copy_code"), None)
            .await
            .unwrap();
        let copy_url = Url::parse(ant_copy.auth_url.as_deref().unwrap()).unwrap();
        let copy_state = copy_url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        let done_copy = mgr
            .input(&ant_copy.flow_id, &format!("manual-code-2#{copy_state}"))
            .await
            .unwrap();
        assert_eq!(done_copy.phase, AuthFlowPhase::Completed);
        let creds = AuthStore::read(temp.path()).unwrap();
        assert!(matches!(
            creds.get("anthropic"),
            Some(StoredCredential::Oauth { access, .. }) if access == "ant-access-manual-code-2"
        ));

        // 3. Codex browser flow completed via manual redirect URL paste
        let codex = mgr.start("codex", Some("browser"), None).await.unwrap();
        let codex_url = Url::parse(codex.auth_url.as_deref().unwrap()).unwrap();
        let codex_state = codex_url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        let done_codex = mgr
            .input(
                &codex.flow_id,
                &format!("http://localhost:1455/auth/callback?code=codex-c1&state={codex_state}"),
            )
            .await
            .unwrap();
        assert_eq!(done_codex.phase, AuthFlowPhase::Completed, "{done_codex:?}");
        assert_eq!(
            done_codex.account.as_deref(),
            Some("codex-user@example.com")
        );
        let creds = AuthStore::read(temp.path()).unwrap();
        assert!(matches!(
            creds.get("openai-codex"),
            Some(StoredCredential::Oauth { account_id: Some(acct), .. }) if acct == "acct_codex_99"
        ));

        server.abort();
    }

    #[tokio::test]
    async fn device_code_flows_for_kimi_copilot_meta_vercel_and_logout_revocation() {
        let kimi_polls = Arc::new(AtomicUsize::new(0));
        let kimi_polls_srv = kimi_polls.clone();
        let copilot_policies = Arc::new(AtomicUsize::new(0));
        let copilot_policies_srv = copilot_policies.clone();
        let vercel_revokes = Arc::new(AtomicUsize::new(0));
        let vercel_revokes_srv = vercel_revokes.clone();
        let base_holder: Arc<std::sync::Mutex<String>> =
            Arc::new(std::sync::Mutex::new(String::new()));
        let base_srv = base_holder.clone();

        let (base, server) = spawn_mock_server(move |req| {
            let b = base_srv.lock().unwrap().clone();
            match req.path.as_str() {
                // Kimi: authorization_pending -> slow_down -> 200 OK
                "/kimi-coding/device_authorization" => MockResponse::json(
                    200,
                    json!({
                        "device_code": "kimi-dc-1",
                        "user_code": "KIMI-42",
                        "verification_uri": format!("{b}/kimi-coding/verify"),
                        "verification_uri_complete": format!("{b}/kimi-coding/verify?c=KIMI-42"),
                        "interval": 0,
                        "expires_in": 300
                    }),
                ),
                "/kimi-coding/token" => {
                    let n = kimi_polls_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    match n {
                        1 => MockResponse::json(400, json!({"error": "authorization_pending"})),
                        2 => MockResponse::json(400, json!({"error": "slow_down", "interval": 1})),
                        _ => MockResponse::json(
                            200,
                            json!({
                                "access_token": "kimi-access-1",
                                "refresh_token": "kimi-refresh-1",
                                "expires_in": 3600
                            }),
                        ),
                    }
                }
                // Copilot: device -> token -> copilot_token -> models -> policy
                "/github-copilot/device/code" => MockResponse::json(
                    200,
                    json!({
                        "device_code": "gh-dc-1",
                        "user_code": "GH-9999",
                        "verification_uri": format!("{b}/github-copilot/verify"),
                        "interval": 0,
                        "expires_in": 300
                    }),
                ),
                "/github-copilot/access_token" => {
                    MockResponse::json(200, json!({"access_token": "gho_token_1"}))
                }
                "/github-copilot/copilot_token" => MockResponse::json(
                    200,
                    json!({
                        "token": "tid=1;exp=2000000000;proxy-ep=proxy.individual.githubcopilot.com",
                        "expires_at": 2_000_000_000
                    }),
                ),
                "/github-copilot/models" => MockResponse::json(
                    200,
                    json!({
                        "data": [
                            {"id": "claude-sonnet-5.5", "model_picker_enabled": true, "policy": {"state": "enabled"}},
                            {"id": "grok-4.7", "model_picker_enabled": true, "policy": {"state": "unconfigured"}}
                        ]
                    }),
                ),
                "/github-copilot/models/grok-4.7/policy" => {
                    copilot_policies_srv.fetch_add(1, Ordering::SeqCst);
                    MockResponse::json(200, json!({"state": "enabled"}))
                }
                // Meta: device -> identity token -> mint daily key
                "/meta/device/authorization" => MockResponse::json(
                    200,
                    json!({
                        "device_code": "meta-dc-1",
                        "user_code": "META-77",
                        "verification_uri": format!("{b}/meta/verify"),
                        "interval": 0,
                        "expires_in": 300
                    }),
                ),
                "/meta/device/token" => {
                    MockResponse::json(200, json!({"access_token": "meta-identity-tok"}))
                }
                "/meta/mint" => {
                    assert_eq!(
                        req.headers.get("x-api-version").map(String::as_str),
                        Some("1.0.0")
                    );
                    MockResponse::json(200, json!({"api_key": "meta-daily-key-1"}))
                }
                // Vercel: OIDC discovery -> device -> token -> revoke
                "/vercel-gateway/.well-known/openid-configuration" => MockResponse::json(
                    200,
                    json!({
                        "issuer": format!("{b}/vercel-gateway"),
                        "device_authorization_endpoint": format!("{b}/vercel-gateway/device"),
                        "token_endpoint": format!("{b}/vercel-gateway/token"),
                        "revocation_endpoint": format!("{b}/vercel-gateway/revoke")
                    }),
                ),
                "/vercel-gateway/device" => MockResponse::json(
                    200,
                    json!({
                        "device_code": "v-dc-1",
                        "user_code": "VCL-11",
                        "verification_uri": format!("{b}/vercel-gateway/verify"),
                        "interval": 0,
                        "expires_in": 300
                    }),
                ),
                "/vercel-gateway/token" => {
                    let id_token = make_jwt(json!({"sub": "user_vercel_42"}));
                    MockResponse::json(
                        200,
                        json!({
                            "access_token": "vercel-access-1",
                            "refresh_token": "vercel-refresh-1",
                            "expires_in": 3600,
                            "token_type": "Bearer",
                            "id_token": id_token
                        }),
                    )
                }
                "/vercel-gateway/revoke" => {
                    vercel_revokes_srv.fetch_add(1, Ordering::SeqCst);
                    MockResponse::json(200, json!({}))
                }
                _ => MockResponse::json(404, json!({"error": "not_found"})),
            }
        })
        .await;
        *base_holder.lock().unwrap() = base.clone();

        let temp = tempfile::tempdir().unwrap();
        let mgr = AuthManager::with_test_base(temp.path().to_path_buf(), base);

        // 1. Kimi device flow (pending -> slow_down -> ok)
        let kimi = mgr.start("kimi", Some("device"), None).await.unwrap();
        assert_eq!(kimi.phase, AuthFlowPhase::DeviceCode);
        assert_eq!(kimi.user_code.as_deref(), Some("KIMI-42"));
        let kimi_done = poll_until_done(&mgr, &kimi.flow_id).await;
        assert_eq!(kimi_done.phase, AuthFlowPhase::Completed, "{kimi_done:?}");
        assert_eq!(kimi_polls.load(Ordering::SeqCst), 3);

        // 2. Copilot enterprise flow (PromptText -> domain input -> device -> models + policy)
        let cop = mgr
            .start("copilot", Some("enterprise"), None)
            .await
            .unwrap();
        assert_eq!(cop.phase, AuthFlowPhase::PromptText);
        let cop_dev = mgr.input(&cop.flow_id, "company.ghe.com").await.unwrap();
        assert_eq!(cop_dev.phase, AuthFlowPhase::DeviceCode);
        let cop_done = poll_until_done(&mgr, &cop_dev.flow_id).await;
        assert_eq!(cop_done.phase, AuthFlowPhase::Completed, "{cop_done:?}");
        assert_eq!(cop_done.account.as_deref(), Some("company.ghe.com"));
        assert_eq!(copilot_policies.load(Ordering::SeqCst), 1);
        let creds = AuthStore::read(temp.path()).unwrap();
        let StoredCredential::Oauth {
            available_models,
            base_url,
            ..
        } = creds.get("github-copilot").unwrap()
        else {
            panic!("expected oauth");
        };
        assert_eq!(
            base_url.as_deref(),
            Some("https://api.individual.githubcopilot.com")
        );
        assert!(available_models.contains(&"claude-sonnet-5.5".to_owned()));
        assert!(available_models.contains(&"grok-4.7".to_owned()));

        // 3. Meta device flow + key minting
        let meta = mgr.start("muse", Some("device"), None).await.unwrap();
        assert_eq!(meta.phase, AuthFlowPhase::DeviceCode);
        let meta_done = poll_until_done(&mgr, &meta.flow_id).await;
        assert_eq!(meta_done.phase, AuthFlowPhase::Completed, "{meta_done:?}");
        let creds = AuthStore::read(temp.path()).unwrap();
        assert!(matches!(
            creds.get("meta"),
            Some(StoredCredential::Oauth { access, refresh, .. })
                if access == "meta-daily-key-1" && refresh == "meta-identity-tok"
        ));

        // 4. Vercel OIDC discovery + device flow + logout remote revocation
        let vercel = mgr.start("vercel", Some("device"), None).await.unwrap();
        assert_eq!(vercel.phase, AuthFlowPhase::DeviceCode);
        let vercel_done = poll_until_done(&mgr, &vercel.flow_id).await;
        assert_eq!(
            vercel_done.phase,
            AuthFlowPhase::Completed,
            "{vercel_done:?}"
        );
        assert_eq!(vercel_done.account.as_deref(), Some("user_vercel_42"));

        let (canonical, removed, revoked) = mgr.logout("gateway").await.unwrap();
        assert_eq!(canonical, "vercel-gateway");
        assert!(removed);
        assert!(revoked);
        assert_eq!(vercel_revokes.load(Ordering::SeqCst), 1);
        assert!(
            !AuthStore::read(temp.path())
                .unwrap()
                .contains_key("vercel-gateway")
        );

        server.abort();
    }

    #[tokio::test]
    async fn expiry_auto_refresh_and_force_replace_single_rotation_guard() {
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls_srv = refresh_calls.clone();

        let (base, server) = spawn_mock_server(move |req| match req.path.as_str() {
            "/openai-codex/token" => {
                let count = refresh_calls_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let jwt = make_jwt(json!({
                    "email": "codex@example.com",
                    "https://api.openai.com/auth": { "chatgpt_account_id": "acct_codex_1" }
                }));
                MockResponse::json(
                    200,
                    json!({
                        "access_token": jwt,
                        "refresh_token": format!("codex-ref-{count}"),
                        "expires_in": 7200
                    }),
                )
            }
            _ => MockResponse::json(404, json!({"error": "not_found"})),
        })
        .await;

        let temp = tempfile::tempdir().unwrap();
        let endpoints = OAuthEndpoints {
            test_base: Some(base),
        };
        let client = Client::new();

        // Save an expired token -> ensure_fresh_credential_inner auto-refreshes
        AuthStore::mutate(temp.path(), |map| {
            map.insert(
                "openai-codex".into(),
                StoredCredential::Oauth {
                    access: "expired-access-0".into(),
                    refresh: "codex-ref-0".into(),
                    expires: now_ms() + 60_000, // within 5-minute refresh margin!
                    account_id: Some("acct_codex_1".into()),
                    email: None,
                    client_id: Some(CODEX_CLIENT_ID.into()),
                    enterprise_domain: None,
                    issuer: None,
                    base_url: None,
                    dpop_key: None,
                    dpop_nonce: None,
                    available_models: vec![],
                },
            );
            Ok(())
        })
        .unwrap();

        let fresh =
            ensure_fresh_credential_inner(temp.path(), &client, &endpoints, "codex", None, None)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
        let StoredCredential::Oauth {
            access: rotated_access,
            refresh: rotated_refresh,
            ..
        } = &fresh
        else {
            panic!("expected oauth");
        };
        assert_ne!(rotated_access, "expired-access-0");
        assert_eq!(rotated_refresh, "codex-ref-1");

        // Concurrent 401 reporting the OLD rejected token must NOT double-rotate!
        let reused = ensure_fresh_credential_inner(
            temp.path(),
            &client,
            &endpoints,
            "openai-codex",
            Some("expired-access-0"),
            None,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reused, fresh);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);

        // A 401 reporting the CURRENT access token MUST rotate once!
        let rotated_again = ensure_fresh_credential_inner(
            temp.path(),
            &client,
            &endpoints,
            "openai-codex",
            Some(rotated_access),
            None,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 2);
        assert!(matches!(
            rotated_again,
            StoredCredential::Oauth { refresh, .. } if refresh == "codex-ref-2"
        ));

        server.abort();
    }

    #[tokio::test]
    async fn google_dpop_code_exchange_nonce_and_clock_skew_refresh_and_revoke() {
        let refresh_attempts = Arc::new(AtomicUsize::new(0));
        let refresh_attempts_srv = refresh_attempts.clone();
        let revoke_seen = Arc::new(AtomicUsize::new(0));
        let revoke_seen_srv = revoke_seen.clone();
        let base_holder: Arc<std::sync::Mutex<String>> =
            Arc::new(std::sync::Mutex::new(String::new()));
        let base_srv = base_holder.clone();

        let expected_nonce = "google-test-nonce";
        let expected_client_id = "test-google-client-id";

        let (base, server) = spawn_mock_server(move |req| {
            let b = base_srv.lock().unwrap().clone();
            let token_url = format!("{b}/google/token");
            match req.path.as_str() {
                "/google/token" => {
                    let dpop_header = req.headers.get("dpop").expect("missing DPoP header");
                    let claims = verify_proof(dpop_header, "POST", &token_url)
                        .expect("DPoP proof failed verification");

                    if req.body.contains("grant_type=authorization_code") {
                        assert_eq!(claims["jti"], sha256_base64url(b"google-auth-code-1"));
                        let id_token = make_jwt(json!({
                            "iss": "https://accounts.google.com",
                            "aud": expected_client_id,
                            "nonce": expected_nonce,
                            "sub": "google-sub-123",
                            "email": "ultra@gmail.com",
                            "exp": now_secs() + 3600
                        }));
                        return MockResponse {
                            status: 200,
                            headers: vec![
                                ("Content-Type".into(), "application/json".into()),
                                ("DPoP-Nonce".into(), "initial-nonce".into()),
                            ],
                            body: json!({
                                "access_token": "goog-access-1",
                                "refresh_token": "goog-refresh-1",
                                "expires_in": 3599,
                                "scope": GOOGLE_SCOPES,
                                "id_token": id_token
                            })
                            .to_string(),
                        };
                    }

                    // Refresh: 1 -> use_dpop_nonce, 2 -> invalid_dpop_proof + Date, 3 -> 200 OK
                    let attempt = refresh_attempts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    match attempt {
                        1 => MockResponse {
                            status: 400,
                            headers: vec![
                                ("Content-Type".into(), "application/json".into()),
                                ("DPoP-Nonce".into(), "fresh-nonce-2".into()),
                            ],
                            body: json!({"error": "use_dpop_nonce"}).to_string(),
                        },
                        2 => {
                            assert_eq!(claims["nonce"], "fresh-nonce-2");
                            MockResponse {
                                status: 400,
                                headers: vec![
                                    ("Content-Type".into(), "application/json".into()),
                                    ("Date".into(), "Sun, 06 Nov 1994 08:49:37 GMT".into()),
                                ],
                                body: json!({"error": "invalid_dpop_proof"}).to_string(),
                            }
                        }
                        _ => {
                            assert_eq!(claims["nonce"], "fresh-nonce-2");
                            assert_eq!(claims["iat"], 784_111_777);
                            MockResponse {
                                status: 200,
                                headers: vec![
                                    ("Content-Type".into(), "application/json".into()),
                                    ("DPoP-Nonce".into(), "final-nonce-3".into()),
                                ],
                                body: json!({
                                    "access_token": "goog-access-2",
                                    "expires_in": 3599
                                })
                                .to_string(),
                            }
                        }
                    }
                }
                "/google/revoke" => {
                    assert!(req.body.contains("token=goog-refresh-1"));
                    revoke_seen_srv.fetch_add(1, Ordering::SeqCst);
                    MockResponse::json(200, json!({}))
                }
                _ => MockResponse::json(404, json!({"error": "not_found"})),
            }
        })
        .await;
        *base_holder.lock().unwrap() = base.clone();

        let temp = tempfile::tempdir().unwrap();
        let endpoints = OAuthEndpoints {
            test_base: Some(base),
        };
        let client = Client::new();
        let (dpop_pair, pkcs8) = DpopKeyPair::generate().unwrap();

        let cred = exchange_google_code(
            &client,
            &endpoints,
            expected_client_id,
            "test-secret",
            "google-auth-code-1",
            "pkce-verifier",
            "http://127.0.0.1:9999/oauth2callback",
            expected_nonce,
            &dpop_pair,
            pkcs8,
        )
        .await
        .unwrap();
        assert_eq!(cred.account_hint().as_deref(), Some("ultra@gmail.com"));

        AuthStore::mutate(temp.path(), |map| {
            map.insert("google".into(), cred);
            Ok(())
        })
        .unwrap();

        // Exercise the REAL production ensure_fresh_credential_inner + Google DPoP retry path!
        let refreshed = ensure_fresh_credential_inner(
            temp.path(),
            &client,
            &endpoints,
            "gemini",
            Some("goog-access-1"),
            Some("test-secret"),
        )
        .await
        .unwrap()
        .unwrap();
        let StoredCredential::Oauth {
            access, dpop_nonce, ..
        } = &refreshed
        else {
            panic!("expected oauth");
        };
        assert_eq!(access, "goog-access-2");
        assert_eq!(dpop_nonce.as_deref(), Some("final-nonce-3"));
        assert_eq!(refresh_attempts.load(Ordering::SeqCst), 3);

        // Exercise the REAL production logout_inner + Google revocation path!
        let (canonical, removed, revoked) =
            logout_inner(temp.path(), &client, &endpoints, "google")
                .await
                .unwrap();
        assert_eq!(canonical, "google");
        assert!(removed);
        assert!(revoked);
        assert_eq!(revoke_seen.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn multi_step_azure_cloudflare_and_custom_models_json_api_key_flows() {
        let temp = tempfile::tempdir().unwrap();
        let mgr = AuthManager::new(temp.path().to_path_buf());

        // Azure: secret -> endpoint URL / resource name -> normalized AZURE_OPENAI_BASE_URL.
        let view = mgr
            .start("azure-openai", Some("api_key"), None)
            .await
            .unwrap();
        assert_eq!(view.provider, "azure");
        assert_eq!(view.phase, AuthFlowPhase::PromptSecret);
        assert!(view.secret_input);

        let view = mgr.input(&view.flow_id, "az-secret-1").await.unwrap();
        assert_eq!(view.phase, AuthFlowPhase::PromptText);
        assert!(!view.secret_input);
        assert_eq!(
            view.prompt_label.as_deref(),
            Some("Azure OpenAI base URL or resource name")
        );

        // Invalid input returns Err and keeps flow on the endpoint step for retry.
        assert!(
            mgr.input(&view.flow_id, "http://insecure.example.com")
                .await
                .is_err()
        );

        let view = mgr.input(&view.flow_id, "my-azure-res").await.unwrap();
        assert_eq!(view.phase, AuthFlowPhase::Completed);
        let stored = AuthStore::read(temp.path()).unwrap();
        assert_eq!(
            stored.get("azure"),
            Some(&StoredCredential::ApiKey {
                key: "az-secret-1".into(),
                env: BTreeMap::from([(
                    "AZURE_OPENAI_BASE_URL".into(),
                    "https://my-azure-res.openai.azure.com/openai/v1".into(),
                )]),
            })
        );

        // Cloudflare Workers AI: secret -> account ID.
        let view = mgr
            .start("cloudflare-workers-ai", Some("api_key"), None)
            .await
            .unwrap();
        assert_eq!(view.phase, AuthFlowPhase::PromptSecret);
        let view = mgr.input(&view.flow_id, "cf-workers-key").await.unwrap();
        assert_eq!(view.phase, AuthFlowPhase::PromptText);
        assert_eq!(view.prompt_label.as_deref(), Some("Cloudflare account ID"));
        let view = mgr.input(&view.flow_id, "acct-workers-1").await.unwrap();
        assert_eq!(view.phase, AuthFlowPhase::Completed);

        // Cloudflare AI Gateway: secret -> account ID -> gateway ID.
        let view = mgr
            .start("cloudflare-ai-gateway", Some("api_key"), None)
            .await
            .unwrap();
        let view = mgr.input(&view.flow_id, "cf-gw-key").await.unwrap();
        assert_eq!(view.phase, AuthFlowPhase::PromptText);
        assert_eq!(view.prompt_label.as_deref(), Some("Cloudflare account ID"));
        let view = mgr.input(&view.flow_id, "acct-gw-1").await.unwrap();
        assert_eq!(view.phase, AuthFlowPhase::PromptText);
        assert_eq!(
            view.prompt_label.as_deref(),
            Some("Cloudflare AI Gateway ID")
        );
        let view = mgr.input(&view.flow_id, "my-gateway").await.unwrap();
        assert_eq!(view.phase, AuthFlowPhase::Completed);
        let stored = AuthStore::read(temp.path()).unwrap();
        assert_eq!(
            stored.get("cloudflare-ai-gateway"),
            Some(&StoredCredential::ApiKey {
                key: "cf-gw-key".into(),
                env: BTreeMap::from([
                    ("CLOUDFLARE_ACCOUNT_ID".into(), "acct-gw-1".into()),
                    ("CLOUDFLARE_GATEWAY_ID".into(), "my-gateway".into()),
                ]),
            })
        );

        // GitHub Copilot supports API key token sign-in.
        let view = mgr
            .start("github-copilot", Some("api_key"), None)
            .await
            .unwrap();
        assert_eq!(view.phase, AuthFlowPhase::PromptSecret);
        let view = mgr.input(&view.flow_id, "ghu_copilot_token").await.unwrap();
        assert_eq!(view.phase, AuthFlowPhase::Completed);

        // Custom models.json aggregators (like magpie) must NOT appear in /login
        // status or accept /login start.
        std::fs::write(
            temp.path().join("models.json"),
            json!({
                "providers": {
                    "magpie": {
                        "protocol": "openai-completion",
                        "base_url": "http://127.0.0.1:8080/v1",
                        "model_metadata": { "demo-1": {} }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let configured = crate::provider::models_json_provider_ids(temp.path()).unwrap();
        let AuthReply::Status { providers, .. } = mgr.status(None, vec![], &configured).unwrap()
        else {
            panic!("expected Status");
        };
        assert_eq!(providers.len(), 40);
        assert!(!providers.iter().any(|p| p.id == "magpie"));
        for pair in providers.windows(2) {
            assert!(
                pair[0].id.to_ascii_lowercase() <= pair[1].id.to_ascii_lowercase(),
                "{} should precede {}",
                pair[0].id,
                pair[1].id
            );
        }
        assert!(mgr.start("magpie", Some("api_key"), None).await.is_err());

        // Legacy/orphaned non-builtin credentials already in auth.json have no
        // login methods (so they stay out of /login) but can still be logged out.
        AuthStore::mutate(temp.path(), |map| {
            map.insert(
                "magpie".into(),
                StoredCredential::ApiKey {
                    key: "sk-legacy-magpie".into(),
                    env: BTreeMap::new(),
                },
            );
            Ok(())
        })
        .unwrap();
        let AuthReply::Status { providers, .. } = mgr.status(None, vec![], &configured).unwrap()
        else {
            panic!("expected Status");
        };
        let orphan = providers.iter().find(|p| p.id == "magpie").unwrap();
        assert!(orphan.signed_in);
        assert!(orphan.methods.is_empty());

        let (canonical, removed, revoked) = mgr.logout("magpie").await.unwrap();
        assert_eq!(canonical, "magpie");
        assert!(removed);
        assert!(!revoked);
        assert!(!AuthStore::read(temp.path()).unwrap().contains_key("magpie"));
    }

    #[tokio::test]
    async fn google_refresh_retries_transient_connection_drops_and_classifies_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_jtis = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_bg = Arc::clone(&seen_jtis);
        let server = tokio::spawn(async move {
            for attempt in 0..3 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                if attempt < 2 {
                    // Simulate an abrupt TCP/TLS EOF before sending any HTTP response.
                    drop(stream);
                    continue;
                }
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if let Some(dpop_line) = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("dpop:"))
                    && let Some(jwt) = dpop_line.split_once(':').map(|(_, v)| v.trim())
                    && let Some(payload_b64) = jwt.split('.').nth(1)
                    && let Ok(bytes) = BASE64_URL_SAFE_NO_PAD.decode(payload_b64)
                    && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
                    && let Some(jti) = val["jti"].as_str()
                {
                    seen_bg.lock().await.push(jti.to_owned());
                }
                let body = json!({
                    "access_token": "goog-access-fresh",
                    "expires_in": 3600,
                    "token_type": "Bearer"
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nDPoP-Nonce: fresh-nonce-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let (_, pkcs8) = DpopKeyPair::generate().unwrap();
        AuthStore::mutate(temp.path(), |map| {
            map.insert(
                "google".into(),
                StoredCredential::Oauth {
                    access: "goog-access-expired".into(),
                    refresh: "goog-refresh-1".into(),
                    expires: 1,
                    account_id: Some("sub-1".into()),
                    email: Some("dev@example.com".into()),
                    client_id: Some(crate::auth::catalog::GOOGLE_DEFAULT_CLIENT_ID.into()),
                    enterprise_domain: None,
                    issuer: None,
                    base_url: None,
                    dpop_key: Some(pkcs8),
                    dpop_nonce: Some("stale-nonce".into()),
                    available_models: vec![],
                },
            );
            Ok(())
        })
        .unwrap();

        let endpoints = OAuthEndpoints {
            test_base: Some(format!("http://{addr}")),
        };
        let client = Client::new();
        let refreshed = ensure_fresh_credential_inner(
            temp.path(),
            &client,
            &endpoints,
            "google",
            None,
            Some("test-secret"),
        )
        .await
        .unwrap()
        .unwrap();
        let StoredCredential::Oauth {
            access, dpop_nonce, ..
        } = refreshed
        else {
            panic!("expected oauth");
        };
        assert_eq!(access, "goog-access-fresh");
        assert_eq!(dpop_nonce.as_deref(), Some("fresh-nonce-1"));
        assert_eq!(seen_jtis.lock().await.len(), 1);
        server.abort();

        // Error classification: permanent auth errors must NOT be classified as transient.
        assert!(!is_transient_refresh_error(&anyhow::anyhow!(
            "Google sign-in is no longer valid (invalid_grant). Sign in again."
        )));
        assert!(!is_transient_refresh_error(&anyhow::anyhow!(
            "Stored Google OAuth credential missing DPoP key; sign in again"
        )));
        assert!(is_transient_refresh_error(&anyhow::anyhow!(
            "Google token refresh request failed: unexpected eof while reading"
        )));
        assert!(is_transient_refresh_error(&anyhow::anyhow!(
            "Google token refresh failed (503 Service Unavailable): temporary"
        )));
    }
}
