//! Interactive TUI `/login` & `/logout` overlay, browser opener, and auth input helpers.
use super::{
    Editor, Line, Tone, ctrl_char, plain_ctrl_c, plain_key, sanitize_inline, text_key,
    truncate_line, wrap_plain,
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, MouseButton, MouseEventKind};
use std::{env, process::Stdio};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
use xh_protocol::auth::{AuthFlowPhase, AuthFlowView, AuthMethodInfo, AuthProviderInfo};

pub(super) const MAX_MODAL_HEIGHT: usize = 16;

const KIND_HINTS: [&str; 4] = [
    "↑↓ select   Enter continue   Esc close",
    "↑↓ select  Enter continue  Esc",
    "Enter continue  Esc",
    "Esc close",
];
const PICKER_HINTS: [&str; 4] = [
    "↑↓ select   Enter continue   Type to filter   Esc back",
    "↑↓ select  Enter continue  Esc back",
    "Enter continue  Esc",
    "Esc",
];
const PICKER_CLOSE_HINTS: [&str; 4] = [
    "↑↓ select   Enter continue   Type to filter   Esc close",
    "↑↓ select  Enter continue  Esc close",
    "Enter continue  Esc close",
    "Esc close",
];
const PICKER_FILTER_HINTS: [&str; 4] = [
    "↑↓ select   Enter continue   Esc clear filter",
    "↑↓ select  Enter  Esc clear",
    "Enter  Esc clear",
    "Esc clear",
];
const LOGOUT_HINTS: [&str; 4] = [
    "↑↓ select   Enter sign out   Esc cancel",
    "↑↓ select  Enter sign out  Esc",
    "Enter sign out  Esc",
    "Esc cancel",
];
const METHOD_HINTS: [&str; 4] = [
    "↑↓ select   Enter start   Esc back",
    "↑↓ select  Enter start  Esc",
    "Enter start  Esc",
    "Esc back",
];
const PROMPT_HINTS: [&str; 4] = [
    "Enter submit   Ctrl+U clear   Esc cancel",
    "Enter submit  Ctrl+U  Esc cancel",
    "Enter submit  Esc cancel",
    "Esc cancel",
];
const BROWSER_HINTS: [&str; 4] = [
    "Enter open & copy URL / submit code   Paste callback   Esc cancel",
    "Enter open URL / submit code  Esc cancel",
    "Enter open/submit  Esc",
    "Esc cancel",
];
const DEVICE_HINTS: [&str; 4] = [
    "Enter copy code & open browser   Esc cancel",
    "Enter copy & open  Esc cancel",
    "Enter open  Esc",
    "Esc cancel",
];
const EXCHANGING_HINTS: [&str; 2] = ["Completing sign-in…   Esc cancel", "Esc cancel"];
const FAILED_HINTS: [&str; 2] = ["Enter or Esc close", "Esc close"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AuthCommand {
    Start {
        provider: String,
        method: Option<String>,
        domain: Option<String>,
    },
    Input {
        flow_id: String,
        input: String,
    },
    Cancel {
        flow_id: String,
    },
    Logout {
        provider: String,
    },
    OpenBrowser {
        url: String,
        copy_text: String,
        copied_label: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Close,
    Redraw,
    Command(AuthCommand),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthKind {
    Account,
    ApiKey,
}

pub(crate) fn parse_auth_kind(raw: &str) -> Option<AuthKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "account" | "oauth" | "subscription" => Some(AuthKind::Account),
        "api" | "api_key" | "api-key" | "apikey" => Some(AuthKind::ApiKey),
        _ => None,
    }
}

pub(crate) fn provider_supports_kind(provider: &AuthProviderInfo, kind: AuthKind) -> bool {
    match kind {
        AuthKind::Account => provider.methods.iter().any(|m| m.kind != "api_key"),
        AuthKind::ApiKey => provider.methods.iter().any(|m| m.kind == "api_key"),
    }
}

pub(crate) fn credential_type_label(provider: &AuthProviderInfo) -> &'static str {
    match provider.credential_kind.as_deref() {
        Some("api_key") => "API key",
        _ if provider.is_subscription => "subscription",
        _ => "account",
    }
}

fn is_same_credential_kind(provider: &AuthProviderInfo, kind: AuthKind) -> bool {
    matches!(
        (kind, provider.credential_kind.as_deref()),
        (AuthKind::Account, Some("oauth") | None) | (AuthKind::ApiKey, Some("api_key"))
    )
}

pub(crate) fn provider_kind_status_text(provider: &AuthProviderInfo, kind: AuthKind) -> String {
    if !provider.signed_in {
        return "not configured".into();
    }
    if is_same_credential_kind(provider, kind) {
        match provider.account.as_deref().filter(|a| !a.is_empty()) {
            Some(acc) => format!("✓ configured · {}", sanitize_inline(acc)),
            None => "✓ configured".into(),
        }
    } else {
        format!("{} configured", credential_type_label(provider))
    }
}

#[derive(Debug, Clone)]
enum BackTarget {
    Providers {
        auth_kind: AuthKind,
        from_root: bool,
        active_provider: Option<String>,
        providers: Vec<AuthProviderInfo>,
        provider_id: String,
    },
    ProviderAuthKind(AuthProviderInfo),
}

#[derive(Debug)]
enum View {
    AuthKind {
        active_provider: Option<String>,
        providers: Vec<AuthProviderInfo>,
        selected: usize,
    },
    ProviderAuthKind {
        provider: AuthProviderInfo,
        selected: usize,
    },
    Providers {
        auth_kind: AuthKind,
        from_root: bool,
        active_provider: Option<String>,
        providers: Vec<AuthProviderInfo>,
        query: String,
        selected: usize,
    },
    Logout {
        active_provider: Option<String>,
        providers: Vec<AuthProviderInfo>,
        selected: usize,
    },
    Methods {
        provider: String,
        provider_name: String,
        flow_id: Option<String>,
        methods: Vec<AuthMethodInfo>,
        selected: usize,
        feedback: Option<String>,
    },
    Flow {
        flow: Box<AuthFlowView>,
        input: Editor,
        feedback: Option<String>,
    },
}

#[derive(Debug)]
pub(crate) struct AuthModal {
    view: View,
    back_target: Option<BackTarget>,
    origin: Option<(usize, usize)>,
    list_top: usize,
    list_view: usize,
    list_page: usize,
    panel_height: usize,
    url_rows: std::ops::Range<usize>,
    auto_opened_flow_id: Option<String>,
}

fn sort_providers_alphabetically(providers: &mut [AuthProviderInfo]) {
    providers.sort_by(|a, b| {
        a.id.to_ascii_lowercase()
            .cmp(&b.id.to_ascii_lowercase())
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
    });
}

impl AuthModal {
    pub(crate) fn login_root(
        active_provider: Option<String>,
        mut providers: Vec<AuthProviderInfo>,
    ) -> Self {
        sort_providers_alphabetically(&mut providers);
        Self {
            view: View::AuthKind {
                active_provider,
                providers,
                selected: 0,
            },
            back_target: None,
            origin: None,
            list_top: 0,
            list_view: 0,
            list_page: 0,
            panel_height: 0,
            url_rows: 0..0,
            auto_opened_flow_id: None,
        }
    }

    pub(crate) fn provider_picker_for_kind(
        auth_kind: AuthKind,
        from_root: bool,
        active_provider: Option<String>,
        mut providers: Vec<AuthProviderInfo>,
    ) -> Self {
        sort_providers_alphabetically(&mut providers);
        let rows = Self::filtered_providers(&providers, auth_kind, "");
        let selected = active_provider
            .as_deref()
            .and_then(|active| rows.iter().position(|&idx| providers[idx].id == active))
            .unwrap_or(0);
        Self {
            view: View::Providers {
                auth_kind,
                from_root,
                active_provider,
                providers,
                query: String::new(),
                selected,
            },
            back_target: None,
            origin: None,
            list_top: 0,
            list_view: 0,
            list_page: 0,
            panel_height: 0,
            url_rows: 0..0,
            auto_opened_flow_id: None,
        }
    }

    pub(crate) fn open_login(
        active_provider: Option<String>,
        providers: Vec<AuthProviderInfo>,
        arg: Option<&str>,
    ) -> Result<(Option<Self>, Option<AuthCommand>), String> {
        let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok((Some(Self::login_root(active_provider, providers)), None));
        };
        if let Some(kind) = parse_auth_kind(raw) {
            return Ok((
                Some(Self::provider_picker_for_kind(
                    kind,
                    false,
                    active_provider,
                    providers,
                )),
                None,
            ));
        }
        let Some(provider) = providers.into_iter().find(|p| {
            p.id.eq_ignore_ascii_case(raw) || p.aliases.iter().any(|a| a.eq_ignore_ascii_case(raw))
        }) else {
            return Err(format!("unknown auth provider: {raw}"));
        };
        let has_account = provider_supports_kind(&provider, AuthKind::Account);
        let has_api = provider_supports_kind(&provider, AuthKind::ApiKey);
        if !has_account && !has_api {
            return Err(format!("unknown auth provider: {raw}"));
        }
        if has_account && has_api {
            let modal = Self {
                view: View::ProviderAuthKind {
                    provider,
                    selected: 0,
                },
                back_target: None,
                origin: None,
                list_top: 0,
                list_view: 0,
                list_page: 0,
                panel_height: 0,
                url_rows: 0..0,
                auto_opened_flow_id: None,
            };
            return Ok((Some(modal), None));
        }
        if has_api {
            return Ok((
                None,
                Some(AuthCommand::Start {
                    provider: provider.id,
                    method: Some("api_key".into()),
                    domain: None,
                }),
            ));
        }
        let account_methods: Vec<_> = provider
            .methods
            .iter()
            .filter(|m| m.kind != "api_key")
            .cloned()
            .collect();
        if account_methods.len() == 1 && account_methods[0].available {
            return Ok((
                None,
                Some(AuthCommand::Start {
                    provider: provider.id,
                    method: Some(account_methods[0].id.clone()),
                    domain: None,
                }),
            ));
        }
        let selected = account_methods
            .iter()
            .position(|m| m.available)
            .unwrap_or(0);
        let modal = Self {
            view: View::Methods {
                provider: provider.id,
                provider_name: provider.name,
                flow_id: None,
                methods: account_methods,
                selected,
                feedback: None,
            },
            back_target: None,
            origin: None,
            list_top: 0,
            list_view: 0,
            list_page: 0,
            panel_height: 0,
            url_rows: 0..0,
            auto_opened_flow_id: None,
        };
        Ok((Some(modal), None))
    }

    pub(crate) fn logout_picker(
        active_provider: Option<String>,
        providers: Vec<AuthProviderInfo>,
    ) -> Self {
        let mut signed_in: Vec<_> = providers.into_iter().filter(|p| p.signed_in).collect();
        sort_providers_alphabetically(&mut signed_in);
        let selected = active_provider
            .as_deref()
            .and_then(|active| signed_in.iter().position(|p| p.id == active))
            .unwrap_or(0);
        Self {
            view: View::Logout {
                active_provider,
                providers: signed_in,
                selected,
            },
            back_target: None,
            origin: None,
            list_top: 0,
            list_view: 0,
            list_page: 0,
            panel_height: 0,
            url_rows: 0..0,
            auto_opened_flow_id: None,
        }
    }

    pub(crate) fn from_flow(flow: AuthFlowView) -> Self {
        let mut modal = Self {
            view: View::Flow {
                flow: Box::new(flow.clone()),
                input: Editor::default(),
                feedback: None,
            },
            back_target: None,
            origin: None,
            list_top: 0,
            list_view: 0,
            list_page: 0,
            panel_height: 0,
            url_rows: 0..0,
            auto_opened_flow_id: None,
        };
        modal.apply_flow(flow);
        modal
    }

    pub(crate) fn apply_flow(&mut self, flow: AuthFlowView) {
        if flow.phase == AuthFlowPhase::ChooseMethod {
            let selected = flow.methods.iter().position(|m| m.available).unwrap_or(0);
            self.view = View::Methods {
                provider: flow.provider,
                provider_name: flow.provider_name,
                flow_id: Some(flow.flow_id),
                methods: flow.methods,
                selected,
                feedback: flow.error,
            };
            return;
        }
        // Preserve in-progress user input and feedback across polling refreshes
        // of the exact same flow, phase, and prompt (e.g. while typing/pasting
        // in Browser phase), while clearing input when a multi-step flow advances
        // to a different prompt label.
        let (input, feedback) = match &mut self.view {
            View::Flow {
                flow: prev,
                input,
                feedback,
            } if prev.flow_id == flow.flow_id
                && prev.phase == flow.phase
                && prev.prompt_label == flow.prompt_label =>
            {
                (std::mem::take(input), feedback.take())
            }
            _ => (Editor::default(), None),
        };
        self.view = View::Flow {
            flow: Box::new(flow),
            input,
            feedback,
        };
    }

    pub(crate) fn take_auto_open_browser_url(&mut self) -> Option<String> {
        let View::Flow { flow, .. } = &self.view else {
            return None;
        };
        if flow.phase != AuthFlowPhase::Browser {
            return None;
        }
        let url = flow.auth_url.as_deref().filter(|u| !u.is_empty())?;
        if self.auto_opened_flow_id.as_deref() == Some(flow.flow_id.as_str()) {
            return None;
        }
        self.auto_opened_flow_id = Some(flow.flow_id.clone());
        Some(url.to_owned())
    }

    pub(crate) fn set_feedback(&mut self, message: impl Into<String>) {
        let msg = message.into();
        match &mut self.view {
            View::Methods { feedback, .. } | View::Flow { feedback, .. } => {
                *feedback = Some(msg);
            }
            _ => {}
        }
    }

    pub(crate) fn active_flow_id(&self) -> Option<String> {
        match &self.view {
            View::Methods { flow_id, .. } => flow_id.clone(),
            View::Flow { flow, .. }
                if !matches!(flow.phase, AuthFlowPhase::Completed | AuthFlowPhase::Failed) =>
            {
                Some(flow.flow_id.clone())
            }
            _ => None,
        }
    }

    pub(crate) fn poll_flow_id(&self) -> Option<String> {
        match &self.view {
            View::Flow { flow, .. }
                if matches!(
                    flow.phase,
                    AuthFlowPhase::Browser | AuthFlowPhase::DeviceCode | AuthFlowPhase::Exchanging
                ) =>
            {
                Some(flow.flow_id.clone())
            }
            _ => None,
        }
    }

    pub(crate) fn accepts_paste(&self) -> bool {
        match &self.view {
            View::Providers { .. } => true,
            View::Flow { flow, .. } => matches!(
                flow.phase,
                AuthFlowPhase::PromptText | AuthFlowPhase::PromptSecret | AuthFlowPhase::Browser
            ),
            _ => false,
        }
    }

    pub(super) fn set_origin(&mut self, top: usize, left: usize) {
        self.origin = Some((top, left));
    }

    pub(super) fn preferred_height(&self) -> usize {
        match &self.view {
            View::AuthKind { .. } | View::ProviderAuthKind { .. } => 7,
            View::Providers {
                providers,
                auth_kind,
                ..
            } => {
                let count = Self::filtered_providers(providers, *auth_kind, "").len();
                (count + 4).clamp(6, MAX_MODAL_HEIGHT)
            }
            View::Logout { providers, .. } => (providers.len() + 4).clamp(5, MAX_MODAL_HEIGHT),
            View::Methods { methods, .. } => (methods.len() * 2 + 5).clamp(7, MAX_MODAL_HEIGHT),
            View::Flow { flow, .. } => match flow.phase {
                AuthFlowPhase::Browser => 15,
                AuthFlowPhase::DeviceCode => 10,
                AuthFlowPhase::PromptText | AuthFlowPhase::PromptSecret => 8,
                AuthFlowPhase::Exchanging | AuthFlowPhase::Failed | AuthFlowPhase::Completed => 6,
                AuthFlowPhase::ChooseMethod => 8,
            },
        }
    }

    fn filtered_providers(
        providers: &[AuthProviderInfo],
        auth_kind: AuthKind,
        query: &str,
    ) -> Vec<usize> {
        let needle = query.trim().to_ascii_lowercase();
        let terms: Vec<_> = needle.split_whitespace().collect();
        providers
            .iter()
            .enumerate()
            .filter(|(_, p)| provider_supports_kind(p, auth_kind))
            .filter(|(_, p)| {
                if terms.is_empty() {
                    return true;
                }
                let haystack = format!(
                    "{} {} {} {}",
                    p.id.to_ascii_lowercase(),
                    p.name.to_ascii_lowercase(),
                    p.description.to_ascii_lowercase(),
                    p.aliases.join(" ").to_ascii_lowercase()
                );
                terms.iter().all(|t| haystack.contains(t))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn hit_list(&self, column: u16, row: u16) -> Option<usize> {
        let (top, left) = self.origin?;
        let rel_row = usize::from(row).checked_sub(top)?;
        if usize::from(column) < left || rel_row >= self.panel_height {
            return None;
        }
        let offset = rel_row.checked_sub(self.list_top)?;
        if offset >= self.list_page {
            return None;
        }
        Some(self.list_view + offset)
    }

    pub(super) fn handle(&mut self, event: Event) -> Option<Outcome> {
        match event {
            Event::Resize(..) => Some(Outcome::Redraw),
            Event::Paste(text) => self.handle_paste(&text),
            Event::Mouse(mouse) => self.handle_mouse(mouse.kind, mouse.column, mouse.row),
            Event::Key(key) => self.handle_key(key),
            _ => None,
        }
    }

    fn handle_paste(&mut self, text: &str) -> Option<Outcome> {
        let cleaned = sanitize_single_line_paste(text);
        if cleaned.is_empty() {
            return None;
        }
        match &mut self.view {
            View::Providers {
                auth_kind,
                providers,
                query,
                selected,
                ..
            } => {
                query.push_str(&cleaned);
                query.truncate(query.floor_char_boundary(128));
                let len = Self::filtered_providers(providers, *auth_kind, query).len();
                *selected = (*selected).min(len.saturating_sub(1));
                Some(Outcome::Redraw)
            }
            View::Flow {
                flow,
                input,
                feedback,
            } if matches!(
                flow.phase,
                AuthFlowPhase::PromptText | AuthFlowPhase::PromptSecret | AuthFlowPhase::Browser
            ) =>
            {
                *feedback = None;
                input.insert_text(&cleaned);
                Some(Outcome::Redraw)
            }
            _ => None,
        }
    }

    fn handle_mouse(&mut self, kind: MouseEventKind, column: u16, row: u16) -> Option<Outcome> {
        let hit = self.hit_list(column, row);
        match &mut self.view {
            View::AuthKind { selected, .. } => match kind {
                MouseEventKind::ScrollUp => {
                    *selected = 0;
                    Some(Outcome::Redraw)
                }
                MouseEventKind::ScrollDown => {
                    *selected = 1;
                    Some(Outcome::Redraw)
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    let at = hit?;
                    if at < 2 {
                        *selected = at;
                        return self.confirm_auth_kind();
                    }
                    None
                }
                _ => None,
            },
            View::ProviderAuthKind { selected, .. } => match kind {
                MouseEventKind::ScrollUp => {
                    *selected = 0;
                    Some(Outcome::Redraw)
                }
                MouseEventKind::ScrollDown => {
                    *selected = 1;
                    Some(Outcome::Redraw)
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    let at = hit?;
                    if at < 2 {
                        *selected = at;
                        return self.confirm_provider_auth_kind();
                    }
                    None
                }
                _ => None,
            },
            View::Providers {
                auth_kind,
                providers,
                query,
                selected,
                ..
            } => {
                let rows = Self::filtered_providers(providers, *auth_kind, query);
                let last = rows.len().saturating_sub(1);
                match kind {
                    MouseEventKind::ScrollUp => {
                        *selected = selected.saturating_sub(1);
                        Some(Outcome::Redraw)
                    }
                    MouseEventKind::ScrollDown => {
                        *selected = (*selected + 1).min(last);
                        Some(Outcome::Redraw)
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let at = hit?;
                        if at < rows.len() {
                            *selected = at;
                            return self.confirm_provider();
                        }
                        None
                    }
                    _ => None,
                }
            }
            View::Logout {
                providers,
                selected,
                ..
            } => {
                let last = providers.len().saturating_sub(1);
                match kind {
                    MouseEventKind::ScrollUp => {
                        *selected = selected.saturating_sub(1);
                        Some(Outcome::Redraw)
                    }
                    MouseEventKind::ScrollDown => {
                        *selected = (*selected + 1).min(last);
                        Some(Outcome::Redraw)
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let at = hit?;
                        if at < providers.len() {
                            let id = providers[at].id.clone();
                            return Some(Outcome::Command(AuthCommand::Logout { provider: id }));
                        }
                        None
                    }
                    _ => None,
                }
            }
            View::Methods {
                methods, selected, ..
            } => {
                let last = methods.len().saturating_sub(1);
                match kind {
                    MouseEventKind::ScrollUp => {
                        *selected = selected.saturating_sub(1);
                        Some(Outcome::Redraw)
                    }
                    MouseEventKind::ScrollDown => {
                        *selected = (*selected + 1).min(last);
                        Some(Outcome::Redraw)
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let at = hit?;
                        if at < methods.len() {
                            *selected = at;
                            return self.confirm_method();
                        }
                        None
                    }
                    _ => None,
                }
            }
            View::Flow { flow, .. } => {
                if !matches!(kind, MouseEventKind::Down(MouseButton::Left)) {
                    return None;
                }
                let (top, left) = self.origin?;
                let rel_row = usize::from(row).checked_sub(top)?;
                if usize::from(column) < left
                    || rel_row >= self.panel_height
                    || !self.url_rows.contains(&rel_row)
                {
                    return None;
                }
                match flow.phase {
                    AuthFlowPhase::Browser => {
                        let url = flow.auth_url.clone()?;
                        Some(Outcome::Command(AuthCommand::OpenBrowser {
                            copy_text: url.clone(),
                            url,
                            copied_label:
                                "Opened browser & copied URL · waiting for browser callback…".into(),
                        }))
                    }
                    AuthFlowPhase::DeviceCode => {
                        let url = flow.auth_url.clone().unwrap_or_default();
                        let code = flow.user_code.clone().unwrap_or_default();
                        if url.is_empty() && code.is_empty() {
                            return None;
                        }
                        let copied_label = if code.is_empty() {
                            "Opened browser · waiting for verification…".into()
                        } else {
                            format!("Copied code {code} · waiting for browser verification…")
                        };
                        Some(Outcome::Command(AuthCommand::OpenBrowser {
                            url,
                            copy_text: code,
                            copied_label,
                        }))
                    }
                    _ => None,
                }
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if plain_ctrl_c(key) {
            if key.kind != KeyEventKind::Press {
                return None;
            }
            return Some(self.cancel_or_close());
        }
        let plain = plain_key(key);
        let is_press = key.kind == KeyEventKind::Press;

        match &self.view {
            View::AuthKind { .. } => self.handle_auth_kind_key(key, plain, is_press),
            View::ProviderAuthKind { .. } => {
                self.handle_provider_auth_kind_key(key, plain, is_press)
            }
            View::Providers { .. } => self.handle_providers_key(key, plain, is_press),
            View::Logout { .. } => self.handle_logout_key(key, plain, is_press),
            View::Methods { .. } => self.handle_methods_key(key, plain, is_press),
            View::Flow { .. } => self.handle_flow_key(key, plain, is_press),
        }
    }

    fn handle_auth_kind_key(
        &mut self,
        key: KeyEvent,
        plain: bool,
        is_press: bool,
    ) -> Option<Outcome> {
        let View::AuthKind { selected, .. } = &mut self.view else {
            return None;
        };
        match key.code {
            KeyCode::Esc if plain && is_press => Some(Outcome::Close),
            KeyCode::Up | KeyCode::Down if plain => {
                *selected = 1 - (*selected).min(1);
                Some(Outcome::Redraw)
            }
            KeyCode::Home if plain => {
                *selected = 0;
                Some(Outcome::Redraw)
            }
            KeyCode::End if plain => {
                *selected = 1;
                Some(Outcome::Redraw)
            }
            KeyCode::Enter if plain && is_press => self.confirm_auth_kind(),
            _ => None,
        }
    }

    fn confirm_auth_kind(&mut self) -> Option<Outcome> {
        let (auth_kind, active_provider, providers) = match &self.view {
            View::AuthKind {
                active_provider,
                providers,
                selected,
            } => (
                if *selected == 0 {
                    AuthKind::Account
                } else {
                    AuthKind::ApiKey
                },
                active_provider.clone(),
                providers.clone(),
            ),
            _ => return None,
        };
        let rows = Self::filtered_providers(&providers, auth_kind, "");
        let selected = active_provider
            .as_deref()
            .and_then(|active| rows.iter().position(|&idx| providers[idx].id == active))
            .unwrap_or(0);
        self.view = View::Providers {
            auth_kind,
            from_root: true,
            active_provider,
            providers,
            query: String::new(),
            selected,
        };
        Some(Outcome::Redraw)
    }

    fn handle_provider_auth_kind_key(
        &mut self,
        key: KeyEvent,
        plain: bool,
        is_press: bool,
    ) -> Option<Outcome> {
        let View::ProviderAuthKind { selected, .. } = &mut self.view else {
            return None;
        };
        match key.code {
            KeyCode::Esc if plain && is_press => Some(Outcome::Close),
            KeyCode::Up | KeyCode::Down if plain => {
                *selected = 1 - (*selected).min(1);
                Some(Outcome::Redraw)
            }
            KeyCode::Home if plain => {
                *selected = 0;
                Some(Outcome::Redraw)
            }
            KeyCode::End if plain => {
                *selected = 1;
                Some(Outcome::Redraw)
            }
            KeyCode::Enter if plain && is_press => self.confirm_provider_auth_kind(),
            _ => None,
        }
    }

    fn confirm_provider_auth_kind(&mut self) -> Option<Outcome> {
        let (provider, auth_kind) = match &self.view {
            View::ProviderAuthKind { provider, selected } => (
                provider.clone(),
                if *selected == 0 {
                    AuthKind::Account
                } else {
                    AuthKind::ApiKey
                },
            ),
            _ => return None,
        };
        self.back_target = Some(BackTarget::ProviderAuthKind(provider.clone()));
        self.activate_provider_kind(provider, auth_kind)
    }

    fn cancel_or_close(&self) -> Outcome {
        if let Some(flow_id) = self.active_flow_id() {
            Outcome::Command(AuthCommand::Cancel { flow_id })
        } else {
            Outcome::Close
        }
    }

    fn handle_providers_key(
        &mut self,
        key: KeyEvent,
        plain: bool,
        is_press: bool,
    ) -> Option<Outcome> {
        let page_step = self.list_page.max(1);
        let View::Providers {
            auth_kind,
            from_root,
            active_provider,
            providers,
            query,
            selected,
        } = &mut self.view
        else {
            return None;
        };
        let kind_copy = *auth_kind;
        let rows = Self::filtered_providers(providers, kind_copy, query);
        let len = rows.len();
        match key.code {
            KeyCode::Esc if plain && is_press => {
                if !query.is_empty() {
                    query.clear();
                    *selected = 0;
                    Some(Outcome::Redraw)
                } else if *from_root {
                    let active_copy = active_provider.clone();
                    let providers_copy = providers.clone();
                    self.view = View::AuthKind {
                        active_provider: active_copy,
                        providers: providers_copy,
                        selected: usize::from(kind_copy == AuthKind::ApiKey),
                    };
                    Some(Outcome::Redraw)
                } else {
                    Some(Outcome::Close)
                }
            }
            KeyCode::Char(_) if ctrl_char(key, 'u') => {
                query.clear();
                *selected = 0;
                Some(Outcome::Redraw)
            }
            KeyCode::Up if plain && len > 0 => {
                *selected = if *selected == 0 {
                    len - 1
                } else {
                    *selected - 1
                };
                Some(Outcome::Redraw)
            }
            KeyCode::Down if plain && len > 0 => {
                *selected = (*selected + 1) % len;
                Some(Outcome::Redraw)
            }
            KeyCode::PageUp if plain && len > 0 => {
                *selected = selected.saturating_sub(page_step).min(len - 1);
                Some(Outcome::Redraw)
            }
            KeyCode::PageDown if plain && len > 0 => {
                *selected = selected.saturating_add(page_step).min(len - 1);
                Some(Outcome::Redraw)
            }
            KeyCode::Home if plain => {
                *selected = 0;
                Some(Outcome::Redraw)
            }
            KeyCode::End if plain && len > 0 => {
                *selected = len - 1;
                Some(Outcome::Redraw)
            }
            KeyCode::Backspace | KeyCode::Delete if plain => {
                if query.pop().is_some() {
                    let next_len = Self::filtered_providers(providers, kind_copy, query).len();
                    *selected = (*selected).min(next_len.saturating_sub(1));
                    Some(Outcome::Redraw)
                } else {
                    None
                }
            }
            KeyCode::Enter if plain && is_press => self.confirm_provider(),
            KeyCode::Char(c) if text_key(key) && !c.is_control() && query.len() < 128 => {
                query.push(c);
                let next_len = Self::filtered_providers(providers, kind_copy, query).len();
                *selected = (*selected).min(next_len.saturating_sub(1));
                Some(Outcome::Redraw)
            }
            _ => None,
        }
    }

    fn confirm_provider(&mut self) -> Option<Outcome> {
        let (provider, auth_kind, back) = {
            let View::Providers {
                auth_kind,
                from_root,
                active_provider,
                providers,
                query,
                selected,
            } = &self.view
            else {
                return None;
            };
            let rows = Self::filtered_providers(providers, *auth_kind, query);
            let idx = *rows.get(*selected).or_else(|| rows.first())?;
            let chosen = providers[idx].clone();
            let back = BackTarget::Providers {
                auth_kind: *auth_kind,
                from_root: *from_root,
                active_provider: active_provider.clone(),
                providers: providers.clone(),
                provider_id: chosen.id.clone(),
            };
            (chosen, *auth_kind, back)
        };
        self.back_target = Some(back);
        self.activate_provider_kind(provider, auth_kind)
    }

    fn activate_provider_kind(
        &mut self,
        provider: AuthProviderInfo,
        auth_kind: AuthKind,
    ) -> Option<Outcome> {
        if auth_kind == AuthKind::ApiKey {
            return Some(Outcome::Command(AuthCommand::Start {
                provider: provider.id,
                method: Some("api_key".into()),
                domain: None,
            }));
        }
        let methods: Vec<_> = provider
            .methods
            .into_iter()
            .filter(|m| m.kind != "api_key")
            .collect();
        if methods.len() == 1 && methods[0].available {
            return Some(Outcome::Command(AuthCommand::Start {
                provider: provider.id,
                method: Some(methods[0].id.clone()),
                domain: None,
            }));
        }
        if methods.is_empty() {
            return Some(Outcome::Command(AuthCommand::Start {
                provider: provider.id,
                method: None,
                domain: None,
            }));
        }
        let selected = methods.iter().position(|m| m.available).unwrap_or(0);
        self.view = View::Methods {
            provider: provider.id,
            provider_name: provider.name,
            flow_id: None,
            methods,
            selected,
            feedback: None,
        };
        Some(Outcome::Redraw)
    }

    fn handle_logout_key(&mut self, key: KeyEvent, plain: bool, is_press: bool) -> Option<Outcome> {
        let page_step = self.list_page.max(1);
        let View::Logout {
            providers,
            selected,
            ..
        } = &mut self.view
        else {
            return None;
        };
        let len = providers.len();
        match key.code {
            KeyCode::Esc if plain && is_press => Some(Outcome::Close),
            KeyCode::Up if plain && len > 0 => {
                *selected = if *selected == 0 {
                    len - 1
                } else {
                    *selected - 1
                };
                Some(Outcome::Redraw)
            }
            KeyCode::Down if plain && len > 0 => {
                *selected = (*selected + 1) % len;
                Some(Outcome::Redraw)
            }
            KeyCode::PageUp if plain && len > 0 => {
                *selected = selected.saturating_sub(page_step).min(len - 1);
                Some(Outcome::Redraw)
            }
            KeyCode::PageDown if plain && len > 0 => {
                *selected = selected.saturating_add(page_step).min(len - 1);
                Some(Outcome::Redraw)
            }
            KeyCode::Home if plain => {
                *selected = 0;
                Some(Outcome::Redraw)
            }
            KeyCode::End if plain && len > 0 => {
                *selected = len - 1;
                Some(Outcome::Redraw)
            }
            KeyCode::Enter if plain && is_press => {
                let provider = providers.get(*selected).or_else(|| providers.first())?;
                Some(Outcome::Command(AuthCommand::Logout {
                    provider: provider.id.clone(),
                }))
            }
            _ => None,
        }
    }

    fn handle_methods_key(
        &mut self,
        key: KeyEvent,
        plain: bool,
        is_press: bool,
    ) -> Option<Outcome> {
        match key.code {
            KeyCode::Esc if plain && is_press => {
                let flow_id = match &self.view {
                    View::Methods { flow_id, .. } => flow_id.clone(),
                    _ => None,
                };
                if let Some(flow_id) = flow_id {
                    return Some(Outcome::Command(AuthCommand::Cancel { flow_id }));
                }
                if let Some(back) = self.back_target.take() {
                    match back {
                        BackTarget::Providers {
                            auth_kind,
                            from_root,
                            active_provider,
                            providers,
                            provider_id,
                        } => {
                            let rows = Self::filtered_providers(&providers, auth_kind, "");
                            let selected = rows
                                .iter()
                                .position(|&idx| providers[idx].id == provider_id)
                                .unwrap_or(0);
                            self.view = View::Providers {
                                auth_kind,
                                from_root,
                                active_provider,
                                providers,
                                query: String::new(),
                                selected,
                            };
                        }
                        BackTarget::ProviderAuthKind(provider) => {
                            self.view = View::ProviderAuthKind {
                                provider,
                                selected: 0,
                            };
                        }
                    }
                    return Some(Outcome::Redraw);
                }
                Some(Outcome::Close)
            }
            KeyCode::Up if plain => {
                if let View::Methods {
                    methods,
                    selected,
                    feedback,
                    ..
                } = &mut self.view
                    && !methods.is_empty()
                {
                    *feedback = None;
                    *selected = if *selected == 0 {
                        methods.len() - 1
                    } else {
                        *selected - 1
                    };
                    return Some(Outcome::Redraw);
                }
                None
            }
            KeyCode::Down if plain => {
                if let View::Methods {
                    methods,
                    selected,
                    feedback,
                    ..
                } = &mut self.view
                    && !methods.is_empty()
                {
                    *feedback = None;
                    *selected = (*selected + 1) % methods.len();
                    return Some(Outcome::Redraw);
                }
                None
            }
            KeyCode::Enter if plain && is_press => self.confirm_method(),
            _ => None,
        }
    }

    fn confirm_method(&mut self) -> Option<Outcome> {
        let View::Methods {
            provider,
            flow_id,
            methods,
            selected,
            feedback,
            ..
        } = &mut self.view
        else {
            return None;
        };
        let method = methods.get(*selected).or_else(|| methods.first())?;
        if !method.available {
            *feedback = Some(
                method
                    .unavailable_reason
                    .clone()
                    .unwrap_or_else(|| "This sign-in method is unavailable".into()),
            );
            return Some(Outcome::Redraw);
        }
        let method_id = method.id.clone();
        if let Some(id) = flow_id.clone() {
            Some(Outcome::Command(AuthCommand::Input {
                flow_id: id,
                input: method_id,
            }))
        } else {
            Some(Outcome::Command(AuthCommand::Start {
                provider: provider.clone(),
                method: Some(method_id),
                domain: None,
            }))
        }
    }

    fn handle_flow_key(&mut self, key: KeyEvent, plain: bool, is_press: bool) -> Option<Outcome> {
        let View::Flow {
            flow,
            input,
            feedback,
        } = &mut self.view
        else {
            return None;
        };
        match flow.phase {
            AuthFlowPhase::Failed | AuthFlowPhase::Completed => {
                if plain && is_press && matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
                    return Some(Outcome::Close);
                }
                None
            }
            AuthFlowPhase::Exchanging => {
                if plain && is_press && key.code == KeyCode::Esc {
                    return Some(Outcome::Command(AuthCommand::Cancel {
                        flow_id: flow.flow_id.clone(),
                    }));
                }
                None
            }
            AuthFlowPhase::DeviceCode => {
                if plain && is_press && key.code == KeyCode::Esc {
                    return Some(Outcome::Command(AuthCommand::Cancel {
                        flow_id: flow.flow_id.clone(),
                    }));
                }
                if plain && is_press && key.code == KeyCode::Enter {
                    let url = flow.auth_url.clone().unwrap_or_default();
                    let code = flow.user_code.clone().unwrap_or_default();
                    if !url.is_empty() || !code.is_empty() {
                        let copied_label = if code.is_empty() {
                            "Opened browser · waiting for verification…".into()
                        } else {
                            format!("Copied code {code} · waiting for browser verification…")
                        };
                        return Some(Outcome::Command(AuthCommand::OpenBrowser {
                            url,
                            copy_text: code,
                            copied_label,
                        }));
                    }
                }
                None
            }
            AuthFlowPhase::PromptText | AuthFlowPhase::PromptSecret | AuthFlowPhase::Browser => {
                if plain && is_press && key.code == KeyCode::Esc {
                    return Some(Outcome::Command(AuthCommand::Cancel {
                        flow_id: flow.flow_id.clone(),
                    }));
                }
                if plain && is_press && key.code == KeyCode::Enter {
                    let value = input.expanded_text().trim().to_owned();
                    match flow.phase {
                        AuthFlowPhase::PromptSecret => {
                            if value.is_empty() {
                                *feedback = Some("Enter a valid API key".into());
                                return Some(Outcome::Redraw);
                            }
                            return Some(Outcome::Command(AuthCommand::Input {
                                flow_id: flow.flow_id.clone(),
                                input: value,
                            }));
                        }
                        AuthFlowPhase::PromptText => {
                            return Some(Outcome::Command(AuthCommand::Input {
                                flow_id: flow.flow_id.clone(),
                                input: value,
                            }));
                        }
                        AuthFlowPhase::Browser => {
                            if value.is_empty() {
                                if let Some(url) = flow.auth_url.clone() {
                                    return Some(Outcome::Command(AuthCommand::OpenBrowser {
                                        copy_text: url.clone(),
                                        url,
                                        copied_label:
                                            "Copied authorization URL · waiting for browser callback…"
                                                .into(),
                                    }));
                                }
                                return None;
                            }
                            return Some(Outcome::Command(AuthCommand::Input {
                                flow_id: flow.flow_id.clone(),
                                input: value,
                            }));
                        }
                        _ => return None,
                    }
                }
                if ctrl_char(key, 'u') {
                    input.clear();
                    *feedback = None;
                    return Some(Outcome::Redraw);
                }
                if ctrl_char(key, 'a') {
                    return input.move_home().then_some(Outcome::Redraw);
                }
                if ctrl_char(key, 'e') {
                    return input.move_end().then_some(Outcome::Redraw);
                }
                if let KeyCode::Char(c) = key.code
                    && text_key(key)
                    && !c.is_control()
                {
                    *feedback = None;
                    return input.insert_char(c).then_some(Outcome::Redraw);
                }
                if !plain {
                    return None;
                }
                match key.code {
                    KeyCode::Backspace => {
                        *feedback = None;
                        input.backspace().then_some(Outcome::Redraw)
                    }
                    KeyCode::Delete => {
                        *feedback = None;
                        input.delete().then_some(Outcome::Redraw)
                    }
                    KeyCode::Left => input.move_left().then_some(Outcome::Redraw),
                    KeyCode::Right => input.move_right().then_some(Outcome::Redraw),
                    KeyCode::Home => input.move_home().then_some(Outcome::Redraw),
                    KeyCode::End => input.move_end().then_some(Outcome::Redraw),
                    _ => None,
                }
            }
            AuthFlowPhase::ChooseMethod => None,
        }
    }

    pub(super) fn page(
        &mut self,
        width: usize,
        height: usize,
    ) -> (Vec<Line>, Option<(usize, usize)>) {
        if width == 0 || height == 0 {
            self.panel_height = 0;
            self.list_page = 0;
            self.list_view = 0;
            return (Vec::new(), None);
        }
        self.panel_height = height;
        self.list_page = 0;
        self.list_view = 0;
        self.list_top = 0;

        match &self.view {
            View::AuthKind { .. } => (self.render_auth_kind(width, height), None),
            View::ProviderAuthKind { .. } => (self.render_provider_auth_kind(width, height), None),
            View::Providers { .. } => (self.render_providers(width, height), None),
            View::Logout { .. } => (self.render_logout(width, height), None),
            View::Methods { .. } => (self.render_methods(width, height), None),
            View::Flow { .. } => self.render_flow(width, height),
        }
    }

    fn render_auth_kind(&mut self, width: usize, height: usize) -> Vec<Line> {
        let View::AuthKind { selected, .. } = &self.view else {
            return Vec::new();
        };
        let selected = (*selected).min(1);
        self.render_two_option_kind_selector(
            width,
            height,
            "Select authentication method",
            selected,
            (
                "Sign in with an account",
                "Subscription or account OAuth sign-in",
                None,
            ),
            (
                "Sign in with an API key",
                "Configure a provider API key",
                None,
            ),
        )
    }

    fn render_provider_auth_kind(&mut self, width: usize, height: usize) -> Vec<Line> {
        let View::ProviderAuthKind { provider, selected } = &self.view else {
            return Vec::new();
        };
        let selected = (*selected).min(1);
        let account_status = (provider.signed_in
            && provider.credential_kind.as_deref() == Some("oauth"))
        .then_some("✓ configured");
        let api_status = (provider.signed_in
            && provider.credential_kind.as_deref() == Some("api_key"))
        .then_some("✓ configured");
        let title = format!(
            "Select authentication method for {}",
            sanitize_inline(&provider.name)
        );
        self.render_two_option_kind_selector(
            width,
            height,
            &title,
            selected,
            (
                "Sign in with an account",
                if provider.is_subscription {
                    "Subscription OAuth sign-in"
                } else {
                    "Account OAuth sign-in"
                },
                account_status,
            ),
            (
                "Sign in with an API key",
                "Store a provider API key",
                api_status,
            ),
        )
    }

    fn render_two_option_kind_selector(
        &mut self,
        width: usize,
        height: usize,
        title: &str,
        selected: usize,
        first: (&str, &str, Option<&str>),
        second: (&str, &str, Option<&str>),
    ) -> Vec<Line> {
        let heading = height >= 3;
        let blank = height >= 5;
        let hint = height >= 2;
        let mut lines = Vec::with_capacity(height);
        if heading {
            lines.push(Line::new(Tone::Bold, truncate_line(title, width)));
            if blank {
                lines.push(Line::default());
            }
        }
        self.list_top = lines.len();
        let body =
            height.saturating_sub(usize::from(heading) + usize::from(blank) + usize::from(hint));
        let items = [first, second];
        let shown = body.min(items.len());
        self.list_page = shown;
        self.list_view = 0;

        for (pos, (label, desc, configured)) in items.iter().enumerate().take(shown) {
            let is_sel = pos == selected;
            let mut row = Line::new(
                if is_sel { Tone::Selected } else { Tone::Muted },
                truncate_line(if is_sel { "› " } else { "  " }, width),
            );
            push_clipped(
                &mut row,
                width,
                if is_sel {
                    Tone::SelectedText
                } else {
                    Tone::Text
                },
                label,
            );
            if let Some(status) = configured
                && row.width() + status.width() + 2 <= width
            {
                push_clipped(
                    &mut row,
                    width,
                    if is_sel {
                        Tone::SelectedText
                    } else {
                        Tone::Success
                    },
                    &format!("  {status}"),
                );
            }
            if row.width() + 5 < width {
                push_clipped(
                    &mut row,
                    width,
                    if is_sel { Tone::Selected } else { Tone::Muted },
                    &format!("  · {desc}"),
                );
            }
            if is_sel {
                row.fill(Tone::Selected, width);
            }
            lines.push(row);
        }
        lines.resize_with(height.saturating_sub(usize::from(hint)), Line::default);
        if hint {
            lines.push(hint_line(&KIND_HINTS, width));
        }
        lines
    }

    fn render_providers(&mut self, width: usize, height: usize) -> Vec<Line> {
        let View::Providers {
            auth_kind,
            from_root,
            active_provider,
            providers,
            query,
            selected,
        } = &self.view
        else {
            return Vec::new();
        };
        let rows = Self::filtered_providers(providers, *auth_kind, query);
        let selected = (*selected).min(rows.len().saturating_sub(1));
        let heading = height >= 3;
        let blank = height >= 4;
        let hint = height >= 2;
        let mut lines = Vec::with_capacity(height);
        if heading {
            let title = match auth_kind {
                AuthKind::Account => "Select provider · Account",
                AuthKind::ApiKey => "Select provider · API key",
            };
            let mut head = Line::new(Tone::Bold, truncate_line(title, width));
            if !query.is_empty() && head.width() < width {
                let q = sanitize_inline(query);
                let suffix = truncate_line(&format!("  / {q}"), width - head.width());
                head.push(Tone::Accent, &suffix);
            }
            lines.push(head);
            if blank {
                lines.push(Line::default());
            }
        }
        self.list_top = lines.len();
        let body =
            height.saturating_sub(usize::from(heading) + usize::from(blank) + usize::from(hint));
        self.list_page = body;
        let start = selected
            .saturating_sub(body / 2)
            .min(rows.len().saturating_sub(body));
        self.list_view = start;

        if body > 0 {
            if rows.is_empty() {
                lines.push(Line::new(
                    Tone::Muted,
                    truncate_line("No matching providers", width),
                ));
            } else {
                for (pos, &idx) in rows.iter().enumerate().skip(start).take(body) {
                    let provider = &providers[idx];
                    let is_sel = pos == selected;
                    let is_active = active_provider.as_deref() == Some(provider.id.as_str());
                    let mut row = Line::new(
                        if is_sel { Tone::Selected } else { Tone::Muted },
                        truncate_line(if is_sel { "› " } else { "  " }, width),
                    );
                    push_clipped(
                        &mut row,
                        width,
                        if is_sel {
                            Tone::SelectedText
                        } else {
                            Tone::Text
                        },
                        &sanitize_inline(&provider.id),
                    );
                    let id_col = if width >= 96 {
                        31
                    } else if width >= 76 {
                        24
                    } else {
                        18
                    }
                    .min(width.saturating_sub(6));
                    if row.width() < id_col {
                        let pad = " ".repeat(id_col - row.width());
                        push_clipped(
                            &mut row,
                            width,
                            if is_sel { Tone::Selected } else { Tone::Text },
                            &pad,
                        );
                    } else if row.width() + 2 <= width {
                        push_clipped(
                            &mut row,
                            width,
                            if is_sel { Tone::Selected } else { Tone::Text },
                            "  ",
                        );
                    }
                    let mut badges: Vec<(Tone, String)> = Vec::new();
                    if is_active {
                        badges.push((
                            if is_sel {
                                Tone::SelectedText
                            } else {
                                Tone::Accent
                            },
                            "[active]".into(),
                        ));
                    }
                    if provider.signed_in {
                        if is_same_credential_kind(provider, *auth_kind) {
                            let tag = match provider.account.as_deref().filter(|a| !a.is_empty()) {
                                Some(acc) if width >= 72 => {
                                    format!("✓ configured · {}", sanitize_inline(acc))
                                }
                                _ => "✓ configured".into(),
                            };
                            badges.push((
                                if is_sel {
                                    Tone::SelectedText
                                } else {
                                    Tone::Success
                                },
                                tag,
                            ));
                        } else {
                            badges.push((
                                if is_sel {
                                    Tone::SelectedText
                                } else {
                                    Tone::Warning
                                },
                                format!("• {} configured", credential_type_label(provider)),
                            ));
                        }
                    } else if width >= 62 {
                        badges.push((
                            if is_sel { Tone::Selected } else { Tone::Muted },
                            "• not configured".into(),
                        ));
                    }
                    let badges_width: usize = badges.iter().map(|(_, s)| s.width() + 1).sum();
                    let name_budget = width.saturating_sub(row.width() + badges_width + 1);
                    if name_budget >= 6 {
                        let name_limit = row.width() + name_budget;
                        push_clipped(
                            &mut row,
                            name_limit,
                            if is_sel {
                                Tone::SelectedText
                            } else {
                                Tone::Muted
                            },
                            &sanitize_inline(&provider.name),
                        );
                    }
                    for (tone, text) in badges {
                        if row.width() + 1 + text.width() <= width {
                            row.push(if is_sel { Tone::Selected } else { Tone::Text }, " ");
                            row.push(tone, &text);
                        }
                    }
                    if is_sel {
                        row.fill(Tone::Selected, width);
                    }
                    lines.push(row);
                }
            }
        }
        lines.resize_with(height.saturating_sub(usize::from(hint)), Line::default);
        if hint {
            let variants = if !query.is_empty() {
                &PICKER_FILTER_HINTS
            } else if *from_root {
                &PICKER_HINTS
            } else {
                &PICKER_CLOSE_HINTS
            };
            lines.push(hint_line(variants, width));
        }
        lines
    }

    fn render_logout(&mut self, width: usize, height: usize) -> Vec<Line> {
        let View::Logout {
            active_provider,
            providers,
            selected,
        } = &self.view
        else {
            return Vec::new();
        };
        let selected = (*selected).min(providers.len().saturating_sub(1));
        let heading = height >= 3;
        let blank = height >= 4;
        let hint = height >= 2;
        let mut lines = Vec::with_capacity(height);
        if heading {
            lines.push(Line::new(
                Tone::Bold,
                truncate_line("Sign out of a provider", width),
            ));
            if blank {
                lines.push(Line::default());
            }
        }
        self.list_top = lines.len();
        let body =
            height.saturating_sub(usize::from(heading) + usize::from(blank) + usize::from(hint));
        self.list_page = body;
        let start = selected
            .saturating_sub(body / 2)
            .min(providers.len().saturating_sub(body));
        self.list_view = start;

        if body > 0 {
            if providers.is_empty() {
                lines.push(Line::new(
                    Tone::Muted,
                    truncate_line("No saved subscription logins", width),
                ));
            } else {
                for (pos, provider) in providers.iter().enumerate().skip(start).take(body) {
                    let is_sel = pos == selected;
                    let is_active = active_provider.as_deref() == Some(provider.id.as_str());
                    let mut row = Line::new(
                        if is_sel { Tone::Selected } else { Tone::Muted },
                        truncate_line(if is_sel { "› " } else { "  " }, width),
                    );
                    push_clipped(
                        &mut row,
                        width,
                        if is_sel {
                            Tone::SelectedText
                        } else {
                            Tone::Text
                        },
                        &sanitize_inline(&provider.id),
                    );
                    if row.width() + 2 < width {
                        push_clipped(
                            &mut row,
                            width,
                            if is_sel { Tone::Selected } else { Tone::Muted },
                            &format!(
                                "  {} [{}]",
                                sanitize_inline(&provider.name),
                                credential_type_label(provider)
                            ),
                        );
                    }
                    if let Some(acc) = provider.account.as_deref().filter(|a| !a.is_empty())
                        && row.width() + 4 < width
                    {
                        push_clipped(
                            &mut row,
                            width,
                            if is_sel { Tone::Selected } else { Tone::Muted },
                            &format!(" · {}", sanitize_inline(acc)),
                        );
                    }
                    if is_active && row.width() + 9 <= width {
                        row.push(if is_sel { Tone::Selected } else { Tone::Text }, " ");
                        row.push(
                            if is_sel {
                                Tone::SelectedText
                            } else {
                                Tone::Accent
                            },
                            "[active]",
                        );
                    }
                    if is_sel {
                        row.fill(Tone::Selected, width);
                    }
                    lines.push(row);
                }
            }
        }
        lines.resize_with(height.saturating_sub(usize::from(hint)), Line::default);
        if hint {
            lines.push(hint_line(&LOGOUT_HINTS, width));
        }
        lines
    }

    fn render_methods(&mut self, width: usize, height: usize) -> Vec<Line> {
        let View::Methods {
            provider_name,
            methods,
            selected,
            feedback,
            ..
        } = &self.view
        else {
            return Vec::new();
        };
        let selected = (*selected).min(methods.len().saturating_sub(1));
        let heading = height >= 3;
        let blank = height >= 5;
        let hint = height >= 2;
        let has_feedback = feedback.is_some() && height >= 4;
        let mut lines = Vec::with_capacity(height);
        if heading {
            lines.push(Line::new(
                Tone::Bold,
                truncate_line(
                    &format!("Sign in · {}", sanitize_inline(provider_name)),
                    width,
                ),
            ));
            if blank {
                lines.push(Line::default());
            }
        }
        self.list_top = lines.len();
        let body = height.saturating_sub(
            usize::from(heading)
                + usize::from(blank)
                + usize::from(hint)
                + usize::from(has_feedback),
        );
        self.list_page = body;
        let start = selected
            .saturating_sub(body / 2)
            .min(methods.len().saturating_sub(body));
        self.list_view = start;

        for (pos, method) in methods.iter().enumerate().skip(start).take(body) {
            let is_sel = pos == selected;
            let mut row = Line::new(
                if is_sel { Tone::Selected } else { Tone::Muted },
                truncate_line(if is_sel { "› " } else { "  " }, width),
            );
            let label_tone = if !method.available {
                if is_sel { Tone::Selected } else { Tone::Muted }
            } else if is_sel {
                Tone::SelectedText
            } else {
                Tone::Text
            };
            push_clipped(&mut row, width, label_tone, &sanitize_inline(&method.label));
            if !method.available {
                let reason = method
                    .unavailable_reason
                    .as_deref()
                    .unwrap_or("unavailable");
                if row.width() + 4 < width {
                    push_clipped(
                        &mut row,
                        width,
                        if is_sel {
                            Tone::Selected
                        } else {
                            Tone::Warning
                        },
                        &format!("  ({})", sanitize_inline(reason)),
                    );
                }
            } else if !method.description.is_empty() && row.width() + 4 < width {
                push_clipped(
                    &mut row,
                    width,
                    if is_sel { Tone::Selected } else { Tone::Muted },
                    &format!("  · {}", sanitize_inline(&method.description)),
                );
            }
            if is_sel {
                row.fill(Tone::Selected, width);
            }
            lines.push(row);
        }
        lines.resize_with(
            height.saturating_sub(usize::from(hint) + usize::from(has_feedback)),
            Line::default,
        );
        if has_feedback && let Some(msg) = feedback {
            lines.push(Line::new(
                Tone::Warning,
                truncate_line(&sanitize_inline(msg), width),
            ));
        }
        if hint {
            lines.push(hint_line(&METHOD_HINTS, width));
        }
        lines
    }

    fn render_flow(&mut self, width: usize, height: usize) -> (Vec<Line>, Option<(usize, usize)>) {
        self.url_rows = 0..0;
        let View::Flow {
            flow,
            input,
            feedback,
        } = &self.view
        else {
            return (Vec::new(), None);
        };
        let hint = height >= 2;
        let max_content = height.saturating_sub(usize::from(hint));
        let mut lines = Vec::with_capacity(height);
        let mut cursor = None;

        let title = match flow.phase {
            AuthFlowPhase::Failed => {
                format!("Sign in failed · {}", sanitize_inline(&flow.provider_name))
            }
            _ => format!("Sign in · {}", sanitize_inline(&flow.provider_name)),
        };
        let title_tone = if flow.phase == AuthFlowPhase::Failed {
            Tone::Error
        } else {
            Tone::Bold
        };
        if lines.len() < max_content {
            lines.push(Line::new(title_tone, truncate_line(&title, width)));
        }

        match flow.phase {
            AuthFlowPhase::PromptText | AuthFlowPhase::PromptSecret => {
                let masked = flow.secret_input || flow.phase == AuthFlowPhase::PromptSecret;
                if let Some(inst) = flow.instructions.as_deref() {
                    push_wrapped(
                        &mut lines,
                        max_content.saturating_sub(2),
                        width,
                        Tone::Muted,
                        inst,
                        2,
                    );
                }
                if let Some(label) = flow.prompt_label.as_deref()
                    && lines.len() + 1 < max_content
                {
                    lines.push(Line::new(
                        Tone::Text,
                        truncate_line(&format!("{}:", sanitize_inline(label)), width),
                    ));
                }
                if lines.len() < max_content {
                    let placeholder = flow.prompt_placeholder.as_deref().unwrap_or("");
                    let (line, col) = render_input_line(input, masked, placeholder, width);
                    let row = lines.len();
                    lines.push(line);
                    cursor = Some((col, row));
                }
                if let Some(msg) = feedback.as_deref().or(flow.error.as_deref())
                    && lines.len() < max_content
                {
                    lines.push(Line::new(
                        Tone::Warning,
                        truncate_line(&sanitize_inline(msg), width),
                    ));
                }
            }
            AuthFlowPhase::Browser => {
                if let Some(inst) = flow.instructions.as_deref() {
                    push_wrapped(
                        &mut lines,
                        max_content.saturating_sub(3),
                        width,
                        Tone::Muted,
                        inst,
                        2,
                    );
                }
                if let Some(url) = flow.auth_url.as_deref() {
                    let clean_url = sanitize_url_display(url);
                    let url_budget = max_content.saturating_sub(lines.len() + 2).max(1);
                    let url_start = lines.len();
                    for (idx, chunk) in wrap_chars(&clean_url, width)
                        .into_iter()
                        .take(url_budget)
                        .enumerate()
                    {
                        if lines.len() < max_content {
                            let mut row =
                                Line::new(Tone::Accent, chunk).with_link(clean_url.clone());
                            if idx > 0 {
                                row.continuation = Some(0);
                            }
                            lines.push(row);
                        }
                    }
                    self.url_rows = url_start..lines.len();
                }
                if let Some(label) = flow.prompt_label.as_deref()
                    && lines.len() + 2 <= max_content
                {
                    lines.push(Line::new(
                        Tone::Muted,
                        truncate_line(&format!("{}:", sanitize_inline(label)), width),
                    ));
                }
                if lines.len() < max_content {
                    let placeholder = flow.prompt_placeholder.as_deref().unwrap_or(
                        "Paste redirect URL or code#state (or press Enter to open browser)",
                    );
                    let (line, col) = render_input_line(input, false, placeholder, width);
                    let row = lines.len();
                    lines.push(line);
                    cursor = Some((col, row));
                }
                if let Some(msg) = feedback.as_deref()
                    && lines.len() < max_content
                {
                    lines.push(Line::new(
                        Tone::Success,
                        truncate_line(&sanitize_inline(msg), width),
                    ));
                }
            }
            AuthFlowPhase::DeviceCode => {
                if let Some(inst) = flow.instructions.as_deref() {
                    push_wrapped(
                        &mut lines,
                        max_content.saturating_sub(3),
                        width,
                        Tone::Muted,
                        inst,
                        2,
                    );
                }
                if let Some(url) = flow.auth_url.as_deref()
                    && lines.len() < max_content
                {
                    let clean_url = sanitize_url_display(url);
                    let mut row = Line::new(Tone::Muted, truncate_line("URL:  ", width))
                        .with_link(clean_url.clone());
                    push_clipped(&mut row, width, Tone::Accent, &clean_url);
                    let url_row = lines.len();
                    lines.push(row);
                    self.url_rows = url_row..url_row + 1;
                }
                if let Some(code) = flow.user_code.as_deref()
                    && lines.len() < max_content
                {
                    let clean_code = sanitize_inline(code);
                    let mut row = Line::new(Tone::Muted, truncate_line("Code: ", width));
                    push_clipped(&mut row, width, Tone::Bold, &clean_code);
                    lines.push(row);
                }
                if lines.len() < max_content {
                    let (tone, msg) = match feedback.as_deref() {
                        Some(fb) => (Tone::Success, sanitize_inline(fb)),
                        None => (Tone::Muted, "Waiting for browser verification…".into()),
                    };
                    lines.push(Line::new(tone, truncate_line(&msg, width)));
                }
            }
            AuthFlowPhase::Exchanging => {
                let msg = flow
                    .instructions
                    .as_deref()
                    .unwrap_or("Completing sign-in…");
                if lines.len() < max_content {
                    lines.push(Line::new(
                        Tone::Working,
                        truncate_line(&sanitize_inline(msg), width),
                    ));
                }
            }
            AuthFlowPhase::Failed => {
                let err = flow.error.as_deref().unwrap_or("Authentication failed");
                push_wrapped(&mut lines, max_content, width, Tone::Error, err, 3);
            }
            AuthFlowPhase::Completed | AuthFlowPhase::ChooseMethod => {}
        }

        lines.resize_with(max_content, Line::default);
        if hint {
            let variants: &[&str] = match flow.phase {
                AuthFlowPhase::PromptText | AuthFlowPhase::PromptSecret => &PROMPT_HINTS,
                AuthFlowPhase::Browser => &BROWSER_HINTS,
                AuthFlowPhase::DeviceCode => &DEVICE_HINTS,
                AuthFlowPhase::Exchanging => &EXCHANGING_HINTS,
                AuthFlowPhase::Failed | AuthFlowPhase::Completed => &FAILED_HINTS,
                AuthFlowPhase::ChooseMethod => &METHOD_HINTS,
            };
            lines.push(hint_line(variants, width));
        }
        (lines, cursor)
    }
}

fn render_input_line(
    editor: &Editor,
    masked: bool,
    placeholder: &str,
    width: usize,
) -> (Line, usize) {
    let prefix = if width >= 2 { "› " } else { "›" };
    let prefix_w = prefix.width();
    let avail = width.saturating_sub(prefix_w);
    let mut line = Line::new(Tone::Accent, truncate_line(prefix, width));
    if avail == 0 {
        return (line, width.saturating_sub(1));
    }
    if editor.text.is_empty() {
        if !placeholder.is_empty() {
            line.push(
                Tone::Muted,
                &truncate_line(&sanitize_inline(placeholder), avail),
            );
        }
        return (line, prefix_w.min(width.saturating_sub(1)));
    }
    if masked {
        let total = editor.text.chars().count();
        let cursor_chars = editor.text[..editor.cursor.min(editor.text.len())]
            .chars()
            .count();
        let win_start = cursor_chars.saturating_sub(avail.saturating_sub(1));
        let shown = total.saturating_sub(win_start).min(avail);
        let bullets = "•".repeat(shown);
        line.push(Tone::Text, &bullets);
        let col = (prefix_w + (cursor_chars - win_start)).min(width.saturating_sub(1));
        return (line, col);
    }
    let clean = sanitize_single_line_paste(&editor.text);
    let cursor_byte = editor.cursor.min(editor.text.len());
    let before = sanitize_single_line_paste(&editor.text[..cursor_byte]);
    let cursor_cols = before.width();
    let scroll_col = cursor_cols.saturating_sub(avail.saturating_sub(1));
    let mut skipped = 0usize;
    let mut taken_w = 0usize;
    let mut visible = String::new();
    for ch in clean.chars() {
        let cw = ch.width().unwrap_or(0);
        if skipped + cw <= scroll_col {
            skipped += cw;
            continue;
        }
        if taken_w + cw > avail {
            break;
        }
        visible.push(ch);
        taken_w += cw;
    }
    line.push(Tone::Text, &visible);
    let col = (prefix_w + cursor_cols.saturating_sub(skipped)).min(width.saturating_sub(1));
    (line, col)
}

fn push_clipped(line: &mut Line, max_width: usize, tone: Tone, text: &str) {
    let rem = max_width.saturating_sub(line.width());
    if rem > 0 {
        line.push(tone, &truncate_line(text, rem));
    }
}

fn push_wrapped(
    lines: &mut Vec<Line>,
    limit: usize,
    width: usize,
    tone: Tone,
    text: &str,
    max_lines: usize,
) {
    let clean = sanitize_auth_text(text);
    for row in wrap_plain(&clean, width).into_iter().take(max_lines) {
        if lines.len() >= limit {
            break;
        }
        lines.push(Line::new(tone, truncate_line(&row, width)));
    }
}

fn hint_line(variants: &[&str], width: usize) -> Line {
    let chosen = variants
        .iter()
        .copied()
        .find(|h| h.width() <= width)
        .unwrap_or_else(|| variants.last().copied().unwrap_or(""));
    Line::new(Tone::Muted, truncate_line(chosen, width))
}

fn sanitize_auth_text(raw: &str) -> String {
    raw.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

fn sanitize_url_display(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).collect()
}

fn sanitize_single_line_paste(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && *c != '\n' && *c != '\r')
        .collect()
}

fn wrap_chars(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut cur_w = 0usize;
    for ch in text.chars() {
        let cw = ch.width().unwrap_or(0);
        if cw > width {
            continue;
        }
        if cur_w + cw > width && !current.is_empty() {
            rows.push(std::mem::take(&mut current));
            cur_w = 0;
        }
        current.push(ch);
        cur_w += cw;
    }
    if !current.is_empty() {
        rows.push(current);
    }
    rows
}

/// Strictly validates that a browser target is an `http://` or `https://` URL
/// without whitespace or control characters.
pub(crate) fn is_valid_browser_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
}

pub(crate) fn browser_disabled_by_env() -> bool {
    env::var("XH_NO_BROWSER").ok().is_some_and(|v| {
        let t = v.trim();
        !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false")
    })
}

/// Best-effort non-blocking local browser launcher. Never opens non-http(s) URLs
/// and silently returns `false` on headless sessions or launcher errors.
pub(crate) fn open_browser_url(url: &str) -> bool {
    if !is_valid_browser_url(url) || browser_disabled_by_env() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let has_display = env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
            || env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_display {
            return false;
        }
        std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_providers() -> Vec<AuthProviderInfo> {
        vec![
            AuthProviderInfo {
                id: "anthropic".into(),
                aliases: vec!["claude".into()],
                name: "Anthropic (Claude Pro/Max)".into(),
                description: "Claude Pro/Max OAuth or API key".into(),
                is_subscription: true,
                signed_in: true,
                credential_kind: Some("oauth".into()),
                account: Some("alice@example.com".into()),
                configured_in_models_json: false,
                methods: vec![
                    AuthMethodInfo {
                        id: "browser".into(),
                        label: "Claude Pro/Max (Browser)".into(),
                        description: "Sign in via browser".into(),
                        kind: "browser_oauth".into(),
                        available: true,
                        unavailable_reason: None,
                    },
                    AuthMethodInfo {
                        id: "api_key".into(),
                        label: "Anthropic API key".into(),
                        description: "Store an Anthropic API key".into(),
                        kind: "api_key".into(),
                        available: true,
                        unavailable_reason: None,
                    },
                ],
            },
            AuthProviderInfo {
                id: "google".into(),
                aliases: vec!["gemini".into()],
                name: "Google (AI Plan & Gemini)".into(),
                description: "Gemini API key or OAuth".into(),
                is_subscription: true,
                signed_in: false,
                credential_kind: None,
                account: None,
                configured_in_models_json: false,
                methods: vec![
                    AuthMethodInfo {
                        id: "api_key".into(),
                        label: "Gemini API key".into(),
                        description: "Store a Gemini API key".into(),
                        kind: "api_key".into(),
                        available: true,
                        unavailable_reason: None,
                    },
                    AuthMethodInfo {
                        id: "browser".into(),
                        label: "Google AI Pro/Ultra Plan (Browser)".into(),
                        description: "Desktop OAuth".into(),
                        kind: "browser_oauth".into(),
                        available: false,
                        unavailable_reason: Some("Set XH_GOOGLE_OAUTH_CLIENT_SECRET".into()),
                    },
                ],
            },
        ]
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, crossterm::event::KeyModifiers::NONE))
    }

    #[test]
    fn browser_url_validation_rejects_unsafe_schemes() {
        assert!(is_valid_browser_url(
            "https://claude.ai/oauth/authorize?code=true"
        ));
        assert!(is_valid_browser_url("http://127.0.0.1:1455/auth/callback"));
        assert!(!is_valid_browser_url("javascript:alert(1)"));
        assert!(!is_valid_browser_url("file:///etc/passwd"));
        assert!(!is_valid_browser_url("data:text/html,hi"));
        assert!(!is_valid_browser_url("https://example.com/a b"));
        assert!(!is_valid_browser_url("https://example.com/\nfoo"));
        assert!(!is_valid_browser_url(""));
    }

    #[test]
    fn picker_separates_account_vs_api_key_and_navigates() {
        let mut modal = AuthModal::login_root(Some("anthropic".into()), sample_providers());
        let (lines, cursor) = modal.page(90, 8);
        assert!(cursor.is_none());
        let root_text: String = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(root_text.contains("Select authentication method"));
        assert!(root_text.contains("Sign in with an account"));
        assert!(root_text.contains("Sign in with an API key"));

        // Enter Account list first
        assert_eq!(modal.handle(key(KeyCode::Enter)), Some(Outcome::Redraw));
        let (lines, _) = modal.page(90, 10);
        let text: String = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Select provider · Account"));
        assert!(text.contains("anthropic"));
        assert!(text.contains("✓ configured"));
        assert!(text.contains("[active]"));
        assert!(!text.contains("[pi]"));
        assert!(!text.contains("[fx]"));

        // Filter by alias "gemini" -> Enter opens Google's account method (which is marked unavailable in sample_providers)
        for ch in "gemini".chars() {
            assert_eq!(modal.handle(key(KeyCode::Char(ch))), Some(Outcome::Redraw));
        }
        assert_eq!(modal.handle(key(KeyCode::Enter)), Some(Outcome::Redraw));
        let (lines, _) = modal.page(90, 10);
        let text: String = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Google AI Pro/Ultra Plan"));
        assert!(!text.contains("Gemini API key"));

        // Esc from methods -> back to Account provider list -> Esc back to root -> Down + Enter into API key list!
        assert_eq!(modal.handle(key(KeyCode::Esc)), Some(Outcome::Redraw));
        assert_eq!(modal.handle(key(KeyCode::Esc)), Some(Outcome::Redraw));
        assert_eq!(modal.handle(key(KeyCode::Down)), Some(Outcome::Redraw));
        assert_eq!(modal.handle(key(KeyCode::Enter)), Some(Outcome::Redraw));

        let (lines, _) = modal.page(90, 10);
        let api_text: String = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(api_text.contains("Select provider · API key"));
        assert!(api_text.contains("• subscription configured"));

        // Selecting Google in API key mode starts `api_key` immediately without intermediate menu!
        assert_eq!(modal.handle(key(KeyCode::Down)), Some(Outcome::Redraw));
        assert_eq!(
            modal.handle(key(KeyCode::Enter)),
            Some(Outcome::Command(AuthCommand::Start {
                provider: "google".into(),
                method: Some("api_key".into()),
                domain: None,
            }))
        );
    }

    #[test]
    fn secret_input_masks_characters_and_supports_paste() {
        let mut modal = AuthModal::from_flow(AuthFlowView {
            flow_id: "f-secret".into(),
            provider: "anthropic".into(),
            provider_name: "Anthropic (Claude Pro/Max)".into(),
            method: "api_key".into(),
            phase: AuthFlowPhase::PromptSecret,
            methods: vec![],
            auth_url: None,
            user_code: None,
            instructions: Some("Paste your Anthropic API key:".into()),
            prompt_label: Some("Anthropic API key".into()),
            prompt_placeholder: Some("Paste API key".into()),
            secret_input: true,
            error: None,
            account: None,
            active_provider: None,
            available_providers: vec![],
        });
        assert!(modal.accepts_paste());
        // Empty enter does not submit
        assert_eq!(modal.handle(key(KeyCode::Enter)), Some(Outcome::Redraw));
        let (lines, _) = modal.page(80, 8);
        let rendered = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Enter a valid API key"));

        // Paste secret and verify it is masked in frame output
        assert_eq!(
            modal.handle(Event::Paste("sk-ant-secret-999\n".into())),
            Some(Outcome::Redraw)
        );
        let (lines, cursor) = modal.page(80, 8);
        assert!(cursor.is_some());
        let rendered = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rendered.contains("sk-ant-secret-999"));
        assert!(rendered.contains("•••••••••••••••••"));

        assert_eq!(
            modal.handle(key(KeyCode::Enter)),
            Some(Outcome::Command(AuthCommand::Input {
                flow_id: "f-secret".into(),
                input: "sk-ant-secret-999".into(),
            }))
        );
    }

    #[test]
    fn prompt_text_allows_empty_enter_for_github_enterprise_domain() {
        let mut modal = AuthModal::from_flow(AuthFlowView {
            flow_id: "f-ent".into(),
            provider: "github-copilot".into(),
            provider_name: "GitHub Copilot".into(),
            method: "enterprise".into(),
            phase: AuthFlowPhase::PromptText,
            methods: vec![],
            auth_url: None,
            user_code: None,
            instructions: Some("Leave blank for github.com".into()),
            prompt_label: Some("GitHub Enterprise domain".into()),
            prompt_placeholder: Some("company.ghe.com".into()),
            secret_input: false,
            error: None,
            account: None,
            active_provider: None,
            available_providers: vec![],
        });
        assert_eq!(
            modal.handle(key(KeyCode::Enter)),
            Some(Outcome::Command(AuthCommand::Input {
                flow_id: "f-ent".into(),
                input: String::new(),
            }))
        );
    }

    #[test]
    fn browser_and_device_phases_handle_open_paste_and_cancel() {
        let mut browser = AuthModal::from_flow(AuthFlowView {
            flow_id: "f-br".into(),
            provider: "anthropic".into(),
            provider_name: "Anthropic".into(),
            method: "browser".into(),
            phase: AuthFlowPhase::Browser,
            methods: vec![],
            auth_url: Some("https://claude.ai/oauth/authorize?state=abc".into()),
            user_code: None,
            instructions: Some("Complete login in your browser".into()),
            prompt_label: Some("Callback URL".into()),
            prompt_placeholder: Some("code#state".into()),
            secret_input: false,
            error: None,
            account: None,
            active_provider: None,
            available_providers: vec![],
        });
        assert_eq!(browser.poll_flow_id().as_deref(), Some("f-br"));
        assert!(matches!(
            browser.handle(key(KeyCode::Enter)),
            Some(Outcome::Command(AuthCommand::OpenBrowser { ref url, .. }))
            if url == "https://claude.ai/oauth/authorize?state=abc"
        ));
        assert_eq!(
            browser.handle(Event::Paste("code123#state456".into())),
            Some(Outcome::Redraw)
        );
        assert_eq!(
            browser.handle(key(KeyCode::Enter)),
            Some(Outcome::Command(AuthCommand::Input {
                flow_id: "f-br".into(),
                input: "code123#state456".into(),
            }))
        );
        assert_eq!(
            browser.handle(key(KeyCode::Esc)),
            Some(Outcome::Command(AuthCommand::Cancel {
                flow_id: "f-br".into(),
            }))
        );

        let mut device = AuthModal::from_flow(AuthFlowView {
            flow_id: "f-dev".into(),
            provider: "github-copilot".into(),
            provider_name: "GitHub Copilot".into(),
            method: "device".into(),
            phase: AuthFlowPhase::DeviceCode,
            methods: vec![],
            auth_url: Some("https://github.com/login/device".into()),
            user_code: Some("ABCD-1234".into()),
            instructions: Some("Enter the code in your browser".into()),
            prompt_label: None,
            prompt_placeholder: None,
            secret_input: false,
            error: None,
            account: None,
            active_provider: None,
            available_providers: vec![],
        });
        let (lines, _) = device.page(80, 10);
        let text = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("ABCD-1234"));
        assert!(text.contains("https://github.com/login/device"));
        assert!(matches!(
            device.handle(key(KeyCode::Enter)),
            Some(Outcome::Command(AuthCommand::OpenBrowser {
                ref url,
                ref copy_text,
                ..
            })) if url == "https://github.com/login/device" && copy_text == "ABCD-1234"
        ));
    }

    #[test]
    fn modal_rendering_stays_within_bounds_on_narrow_and_short_screens() {
        let flows = [
            AuthModal::login_root(Some("anthropic".into()), sample_providers()),
            AuthModal::provider_picker_for_kind(
                AuthKind::Account,
                true,
                Some("anthropic".into()),
                sample_providers(),
            ),
            AuthModal::logout_picker(Some("anthropic".into()), sample_providers()),
            AuthModal::from_flow(AuthFlowView {
                flow_id: "f1".into(),
                provider: "anthropic".into(),
                provider_name: "Anthropic (Claude Pro/Max)".into(),
                method: "browser".into(),
                phase: AuthFlowPhase::Browser,
                methods: vec![],
                auth_url: Some(format!(
                    "https://claude.ai/oauth/authorize?code=true&s={}",
                    "x".repeat(200)
                )),
                user_code: None,
                instructions: Some("Complete login in your browser\x1b[2J".into()),
                prompt_label: Some("Callback".into()),
                prompt_placeholder: Some("code#state".into()),
                secret_input: false,
                error: None,
                account: None,
                active_provider: None,
                available_providers: vec![],
            }),
            AuthModal::from_flow(AuthFlowView {
                flow_id: "f2".into(),
                provider: "github-copilot".into(),
                provider_name: "GitHub Copilot".into(),
                method: "device".into(),
                phase: AuthFlowPhase::DeviceCode,
                methods: vec![],
                auth_url: Some("https://github.com/login/device".into()),
                user_code: Some("ABCD-1234".into()),
                instructions: Some("Enter code".into()),
                prompt_label: None,
                prompt_placeholder: None,
                secret_input: false,
                error: None,
                account: None,
                active_provider: None,
                available_providers: vec![],
            }),
        ];
        for mut modal in flows {
            for width in [1, 4, 12, 24, 60, 100] {
                for height in [1, 2, 4, 8, 14] {
                    let (lines, cursor) = modal.page(width, height);
                    assert_eq!(lines.len(), height, "w={width} h={height}");
                    for line in &lines {
                        assert!(line.width() <= width, "overflow w={width}: {:?}", line.text);
                        assert!(!line.text.chars().any(char::is_control), "{:?}", line.text);
                    }
                    if let Some((col, row)) = cursor {
                        assert!(col < width, "cursor col {col} >= {width}");
                        assert!(row < height, "cursor row {row} >= {height}");
                    }
                }
            }
        }
    }

    fn forty_api_providers() -> Vec<AuthProviderInfo> {
        (0..40)
            .map(|i| {
                let (id, aliases, name, description) = match i {
                    5 => (
                        "cloudflare-workers-ai".to_owned(),
                        vec!["cf".to_owned(), "workers".to_owned()],
                        "Cloudflare Workers AI".to_owned(),
                        "Cloudflare AI Gateway and Workers AI models".to_owned(),
                    ),
                    28 => (
                        "qwen-token-plan-individual-cn".to_owned(),
                        vec!["qwen".to_owned(), "dashscope".to_owned()],
                        "Qwen Token Plan (CN)".to_owned(),
                        "Alibaba Cloud DashScope token plan".to_owned(),
                    ),
                    _ => (
                        format!("provider-{i:02}"),
                        vec![format!("alias-{i:02}")],
                        format!("Provider {i:02}"),
                        format!("API key provider #{i:02}"),
                    ),
                };
                AuthProviderInfo {
                    id,
                    aliases,
                    name,
                    description,
                    is_subscription: false,
                    signed_in: i < 25,
                    credential_kind: (i < 25).then(|| "api_key".to_owned()),
                    account: None,
                    configured_in_models_json: false,
                    methods: vec![AuthMethodInfo {
                        id: "api_key".into(),
                        label: "API key".into(),
                        description: "Store an API key".into(),
                        kind: "api_key".into(),
                        available: true,
                        unavailable_reason: None,
                    }],
                }
            })
            .collect()
    }

    #[test]
    fn page_keys_scroll_and_clamp_across_forty_providers_and_filter_narrows() {
        let providers = forty_api_providers();
        let mut modal =
            AuthModal::provider_picker_for_kind(AuthKind::ApiKey, true, None, providers.clone());
        // Height 14 -> heading + blank + 11 body rows + hint, so list_page == 11.
        let (lines, _) = modal.page(104, 14);
        assert_eq!(modal.list_page, 11);
        let rendered = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("cloudflare-workers-ai"));

        // PageDown steps by list_page (11) and clamps at the last item (39) instead of wrapping.
        assert_eq!(modal.handle(key(KeyCode::PageDown)), Some(Outcome::Redraw));
        let View::Providers { selected, .. } = &modal.view else {
            panic!("expected Providers view");
        };
        assert_eq!(*selected, 11);

        for _ in 0..5 {
            assert_eq!(modal.handle(key(KeyCode::PageDown)), Some(Outcome::Redraw));
        }
        let View::Providers { selected, .. } = &modal.view else {
            panic!("expected Providers view");
        };
        assert_eq!(*selected, 39);

        // PageUp steps back by list_page and clamps at 0 instead of wrapping.
        assert_eq!(modal.handle(key(KeyCode::PageUp)), Some(Outcome::Redraw));
        let View::Providers { selected, .. } = &modal.view else {
            panic!("expected Providers view");
        };
        assert_eq!(*selected, 28);

        for _ in 0..5 {
            assert_eq!(modal.handle(key(KeyCode::PageUp)), Some(Outcome::Redraw));
        }
        let View::Providers { selected, .. } = &modal.view else {
            panic!("expected Providers view");
        };
        assert_eq!(*selected, 0);

        // Type-to-filter narrows across id / alias / description and Enter picks the match.
        for ch in "cf gateway".chars() {
            assert_eq!(modal.handle(key(KeyCode::Char(ch))), Some(Outcome::Redraw));
        }
        let (filtered_lines, _) = modal.page(104, 14);
        let filtered_text = filtered_lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(filtered_text.contains("cloudflare-workers-ai"));
        assert!(!filtered_text.contains("provider-00"));
        assert_eq!(
            modal.handle(key(KeyCode::Enter)),
            Some(Outcome::Command(AuthCommand::Start {
                provider: "cloudflare-workers-ai".into(),
                method: Some("api_key".into()),
                domain: None,
            }))
        );

        // Logout picker also supports PageDown / PageUp clamping across 25 signed-in providers.
        let mut logout = AuthModal::logout_picker(None, providers);
        let _ = logout.page(104, 14);
        assert_eq!(logout.list_page, 11);
        assert_eq!(logout.handle(key(KeyCode::PageDown)), Some(Outcome::Redraw));
        let View::Logout { selected, .. } = &logout.view else {
            panic!("expected Logout view");
        };
        assert_eq!(*selected, 11);
        for _ in 0..4 {
            assert_eq!(logout.handle(key(KeyCode::PageDown)), Some(Outcome::Redraw));
        }
        let View::Logout { selected, .. } = &logout.view else {
            panic!("expected Logout view");
        };
        assert_eq!(*selected, 24);
        for _ in 0..4 {
            assert_eq!(logout.handle(key(KeyCode::PageUp)), Some(Outcome::Redraw));
        }
        let View::Logout { selected, .. } = &logout.view else {
            panic!("expected Logout view");
        };
        assert_eq!(*selected, 0);
    }

    #[test]
    fn apply_flow_clears_editor_when_prompt_label_changes_and_preserves_browser_poll() {
        let step1 = AuthFlowView {
            flow_id: "f-cf".into(),
            provider: "cloudflare-ai-gateway".into(),
            provider_name: "Cloudflare AI Gateway".into(),
            method: "api_key".into(),
            phase: AuthFlowPhase::PromptText,
            methods: vec![],
            auth_url: None,
            user_code: None,
            instructions: Some("Enter your Cloudflare account ID".into()),
            prompt_label: Some("Cloudflare account ID".into()),
            prompt_placeholder: Some("account-id".into()),
            secret_input: false,
            error: None,
            account: None,
            active_provider: None,
            available_providers: vec![],
        };
        let mut modal = AuthModal::from_flow(step1.clone());
        assert_eq!(
            modal.handle(Event::Paste("acct-12345".into())),
            Some(Outcome::Redraw)
        );
        let View::Flow { input, .. } = &modal.view else {
            panic!("expected Flow view");
        };
        assert_eq!(input.expanded_text(), "acct-12345");

        // Advancing to a second PromptText step with a new prompt_label clears the Editor.
        let mut step2 = step1;
        step2.prompt_label = Some("Cloudflare AI Gateway ID".into());
        step2.prompt_placeholder = Some("gateway-id".into());
        modal.apply_flow(step2);
        let View::Flow { input, .. } = &modal.view else {
            panic!("expected Flow view");
        };
        assert_eq!(input.expanded_text(), "");

        // Same-flow Browser polling refresh with unchanged prompt_label preserves typed text.
        let browser = AuthFlowView {
            flow_id: "f-br-poll".into(),
            provider: "anthropic".into(),
            provider_name: "Anthropic".into(),
            method: "browser".into(),
            phase: AuthFlowPhase::Browser,
            methods: vec![],
            auth_url: Some("https://claude.ai/oauth/authorize".into()),
            user_code: None,
            instructions: Some("Complete login in your browser".into()),
            prompt_label: Some("Callback URL".into()),
            prompt_placeholder: Some("code#state".into()),
            secret_input: false,
            error: None,
            account: None,
            active_provider: None,
            available_providers: vec![],
        };
        modal.apply_flow(browser.clone());
        assert_eq!(
            modal.handle(Event::Paste("partial-callback".into())),
            Some(Outcome::Redraw)
        );
        modal.apply_flow(browser);
        let View::Flow { input, .. } = &modal.view else {
            panic!("expected Flow view");
        };
        assert_eq!(input.expanded_text(), "partial-callback");
    }

    #[test]
    fn browser_url_auto_opens_once_links_every_wrapped_row_and_opens_on_click() {
        use crossterm::event::{KeyModifiers, MouseEvent};

        let full_google_url = "https://accounts.google.com/o/oauth2/v2/auth?response_type=code&client_id=1023131902207-qip7ip8p3hl0hi4cptjkv2dkigkt03om.apps.googleusercontent.com&redirect_uri=http%3A%2F%2F127.0.0.1%3A54321%2Foauth2callback&scope=openid%20email%20profile%20https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgenerative-language.peruserquota&code_challenge=challenge_xyz_1234567890&code_challenge_method=S256&state=state_abc_1234567890&nonce=nonce_def_1234567890";
        let flow = AuthFlowView {
            flow_id: "flow-google-1".into(),
            provider: "google".into(),
            provider_name: "Google (AI Plan & Gemini)".into(),
            method: "browser".into(),
            phase: AuthFlowPhase::Browser,
            methods: vec![],
            auth_url: Some(full_google_url.into()),
            user_code: None,
            instructions: Some(
                "Continue with Google in your browser. If the browser is on another machine, paste the final redirect URL here."
                    .into(),
            ),
            prompt_label: Some("Redirect URL".into()),
            prompt_placeholder: Some("http://127.0.0.1:54321/oauth2callback".into()),
            secret_input: false,
            error: None,
            account: None,
            active_provider: None,
            available_providers: vec![],
        };

        let mut modal = AuthModal::from_flow(flow.clone());
        // Auto-open triggers once for flow-google-1, then returns None on poll refreshes.
        assert_eq!(
            modal.take_auto_open_browser_url().as_deref(),
            Some(full_google_url)
        );
        modal.apply_flow(flow);
        assert_eq!(modal.take_auto_open_browser_url(), None);

        modal.set_origin(4, 2);
        let h = modal.preferred_height();
        let (lines, _) = modal.page(80, h);
        assert!(!modal.url_rows.is_empty());
        // Every wrapped URL row carries the full OSC 8 link and soft-wrap continuation=Some(0) on rows 1..N,
        // and joining them reconstructs the exact 430+ char URL with zero truncation!
        let mut joined = String::new();
        for (idx, row_idx) in modal.url_rows.clone().enumerate() {
            let line = &lines[row_idx];
            assert_eq!(line.link.as_deref(), Some(full_google_url));
            if idx == 0 {
                assert_eq!(line.continuation, None);
            } else {
                assert_eq!(line.continuation, Some(0));
            }
            joined.push_str(&line.text);
        }
        assert_eq!(joined, full_google_url);

        // Clicking any wrapped URL row dispatches OpenBrowser with the complete URL.
        let click_row = (4 + modal.url_rows.start) as u16;
        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 5,
            row: click_row,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            modal.handle(click),
            Some(Outcome::Command(AuthCommand::OpenBrowser {
                url: full_google_url.into(),
                copy_text: full_google_url.into(),
                copied_label: "Opened browser & copied URL · waiting for browser callback…".into(),
            }))
        );
    }
}
