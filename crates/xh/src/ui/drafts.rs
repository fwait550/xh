//! Local `/draft` command parsing and Web text draft synchronization.
use super::{State, Terminal, sanitize_inline, sanitize_input, truncate_line};
use crate::protocol::MAX_PROMPT_BYTES;

impl Terminal {
    pub(super) async fn handle_draft(&mut self, command: DraftCommand, session: &str) {
        let text = match &command {
            DraftCommand::Save(text) => Some(text.clone()),
            DraftCommand::List | DraftCommand::Load(_) => None,
        };
        let profile = match crate::transport::Profile::resolve() {
            Ok(profile) => profile,
            Err(error) => {
                self.state.menu.reset();
                self.state.menu.hint = format!("Draft unavailable · {error}");
                return;
            }
        };
        let request = crate::protocol::Request::Draft {
            session: session.to_owned(),
            text,
        };
        let reply = match crate::transport::rpc(&profile, request, false).await {
            Ok(reply) => reply,
            Err(error) => {
                self.state.menu.reset();
                self.state.menu.hint = format!("Draft unavailable · {error}");
                return;
            }
        };
        let crate::protocol::Reply::Drafts { data } = reply else {
            self.state.menu.reset();
            self.state.menu.hint = "Draft unavailable · unexpected server reply".into();
            return;
        };
        match command {
            DraftCommand::Save(_) => {
                self.state.menu.reset();
                self.state.menu.hint = "Draft saved".into();
            }
            DraftCommand::List => {
                let message = match parse_web_drafts(data) {
                    Ok(drafts) => web_drafts_message(&drafts),
                    Err(message) => message,
                };
                self.state.menu.reset();
                self.state.menu.hint = message;
            }
            DraftCommand::Load(index) => {
                let drafts = match parse_web_drafts(data) {
                    Ok(drafts) => drafts,
                    Err(message) => {
                        self.state.menu.reset();
                        self.state.menu.hint = message;
                        return;
                    }
                };
                let selected = match index {
                    Some(index) if (1..=drafts.len()).contains(&index) => index - 1,
                    Some(index) => {
                        self.state.menu.reset();
                        self.state.menu.hint = if drafts.is_empty() {
                            "No saved drafts".into()
                        } else {
                            format!("Draft {index} not found · {} saved", drafts.len())
                        };
                        return;
                    }
                    None if drafts.len() == 1 => 0,
                    None if drafts.is_empty() => {
                        self.state.menu.reset();
                        self.state.menu.hint = "No saved drafts".into();
                        return;
                    }
                    None => {
                        self.state.menu.reset();
                        self.state.menu.hint =
                            format!("{} · Use /draft load INDEX", web_drafts_message(&drafts));
                        return;
                    }
                };
                let message = match load_web_draft(&mut self.state, &drafts[selected], selected + 1)
                {
                    Ok(message) => message,
                    Err(message) => {
                        self.state.menu.reset();
                        message
                    }
                };
                self.state.menu.hint = message;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DraftCommand {
    List,
    Save(String),
    Load(Option<usize>),
}

pub(super) fn parse_draft_command(text: &str) -> Result<DraftCommand, String> {
    let usage = "Usage: /draft save TEXT | list | load [INDEX]";
    let text = text.trim_start();
    let Some(after) = text.strip_prefix("/draft") else {
        return Err(usage.into());
    };
    let Some(separator) = after.chars().next().filter(|c| c.is_whitespace()) else {
        return Err(usage.into());
    };
    let after = &after[separator.len_utf8()..];
    if after.is_empty() {
        return Err(usage.into());
    }
    let mut parts = after.splitn(2, char::is_whitespace);
    let subcommand = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("");
    match subcommand {
        "list" if arg.trim().is_empty() => Ok(DraftCommand::List),
        "list" => Err("Use /draft list without arguments".into()),
        "save" if arg.is_empty() => Err("Usage: /draft save TEXT".into()),
        "save" if arg.len() > MAX_PROMPT_BYTES => Err(format!(
            "Draft is too large ({} KiB max)",
            MAX_PROMPT_BYTES / 1024
        )),
        "save" => Ok(DraftCommand::Save(arg.to_owned())),
        "load" if arg.trim().is_empty() => Ok(DraftCommand::Load(None)),
        "load" => match arg.trim().parse::<usize>() {
            Ok(index) if index > 0 => Ok(DraftCommand::Load(Some(index))),
            _ => Err("Usage: /draft load INDEX".into()),
        },
        _ => Err(usage.into()),
    }
}

pub(super) fn is_draft_command(text: &str) -> bool {
    let text = text.trim_start();
    text.strip_prefix("/draft")
        .is_some_and(|rest| rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace))
}

#[derive(serde::Deserialize)]
pub(super) struct WebDraft {
    #[serde(default)]
    pub(super) device: String,
    #[serde(default)]
    pub(super) name: String,
    #[serde(default)]
    pub(super) text: String,
    #[serde(default)]
    pub(super) revision: u64,
}

#[derive(serde::Deserialize)]
struct WebDrafts {
    #[serde(default)]
    drafts: Vec<WebDraft>,
}

pub(super) fn parse_web_drafts(data: serde_json::Value) -> Result<Vec<WebDraft>, String> {
    serde_json::from_value::<WebDrafts>(data)
        .map(|reply| reply.drafts)
        .map_err(|_| "Invalid drafts response".into())
}

fn web_draft_device(draft: &WebDraft) -> String {
    let device = sanitize_inline(&draft.device);
    let name = sanitize_inline(&draft.name);
    match (device.is_empty(), name.is_empty()) {
        (true, true) => "unknown".into(),
        (false, true) => device,
        (true, false) => name,
        (false, false) if device == name => device,
        (false, false) => format!("{device}/{name}"),
    }
}

pub(super) fn web_drafts_message(drafts: &[WebDraft]) -> String {
    if drafts.is_empty() {
        return "No saved drafts".into();
    }
    let entries = drafts
        .iter()
        .enumerate()
        .map(|(index, draft)| {
            let preview = if draft.text.is_empty() {
                "(empty)".to_owned()
            } else {
                truncate_line(&sanitize_inline(&draft.text), 32)
            };
            format!(
                "[{}] {} r{}: {preview}",
                index + 1,
                web_draft_device(draft),
                draft.revision
            )
        })
        .collect::<Vec<_>>()
        .join(" · ");
    format!("Drafts ({}) · {entries}", drafts.len())
}

pub(super) fn load_web_draft(
    state: &mut State,
    draft: &WebDraft,
    index: usize,
) -> Result<String, String> {
    if !state.editor.text.is_empty() || !state.images.is_empty() {
        return Err("Draft not loaded · input is not empty".into());
    }
    if sanitize_input(&draft.text).len() > MAX_PROMPT_BYTES {
        return Err(format!(
            "Draft too large for TUI input ({MAX_PROMPT_BYTES} bytes max)"
        ));
    }
    state.editor.restore(draft.text.clone());
    state.menu.reset();
    Ok(format!(
        "Loaded draft {index} from {}",
        web_draft_device(draft)
    ))
}
