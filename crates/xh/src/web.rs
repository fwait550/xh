//! Local web gateway and its management CLI.
mod api;
mod assets;
mod auth;
mod backend;
mod directories;
pub(crate) mod drafts;
pub(crate) mod push;
pub(crate) use backend::Gateway;

use crate::protocol::{Reply, Request, safe_text};
use crate::transport::{Profile, rpc};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde_json::Value;
use std::io::{self, Write};

#[derive(Clone, Debug, Subcommand)]
pub(crate) enum Action {
    /// Show web interface state and address.
    Status,
    /// Start the web interface.
    Start,
    /// Stop the web interface.
    Stop,
    /// Pair a new device.
    Pair {
        /// Pair a view-only device.
        #[arg(long)]
        view: bool,
    },
    /// List paired devices.
    Devices,
    /// Revoke a paired device.
    Revoke {
        /// Device identifier shown by `xh web devices`.
        id: String,
    },
}

impl Action {
    fn request(&self) -> Request {
        let (action, id) = match self {
            Self::Status => ("status", None),
            Self::Start => ("start", None),
            Self::Stop => ("stop", None),
            Self::Pair { view: false } => ("pair", None),
            Self::Pair { view: true } => ("pair_view", None),
            Self::Devices => ("devices", None),
            Self::Revoke { id } => ("revoke", Some(id.clone())),
        };
        Request::Web {
            action: action.into(),
            id,
        }
    }

    fn launch(&self) -> bool {
        matches!(self, Self::Start | Self::Pair { .. })
    }
}

pub(crate) async fn run(profile: &Profile, action: Action, json: bool) -> Result<()> {
    let request = action.request();
    let reply = match rpc(profile, request, action.launch()).await {
        Err(e) if e.to_string().contains("invalid xh message") => bail!(
            "the running server predates xh Web. Finish active tasks and save drafts, then run `xh server stop` and `xh web start`"
        ),
        result => result?,
    };
    let output = format_reply(&reply, &action, json)?;
    let mut out = io::stdout().lock();
    writeln!(out, "{output}")?;
    Ok(())
}

fn format_reply(reply: &Reply, action: &Action, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string(reply)?);
    }
    match reply {
        Reply::Web { data } => format_web(data, action),
        Reply::Server { running: false, .. } => Ok("stopped".into()),
        _ => bail!("unexpected response to web command"),
    }
}

fn format_web(data: &Value, action: &Action) -> Result<String> {
    match action {
        Action::Status | Action::Start | Action::Stop => format_state(data),
        Action::Pair { view } => format_pair(data, *view),
        Action::Devices => format_devices(data),
        Action::Revoke { id } => Ok(format!("revoked {}", safe_text(id))),
    }
}

fn format_state(data: &Value) -> Result<String> {
    let mut parts = Vec::new();
    if let Some(running) = data.get("running").and_then(Value::as_bool) {
        parts.push(if running {
            "running".into()
        } else {
            "stopped".into()
        });
    }
    if let Some(url) = data.get("url").and_then(Value::as_str) {
        parts.push(safe_text(url));
    }
    if let Some(error) = data
        .get("error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
    {
        parts.push(safe_text(error));
    }
    if parts.is_empty() {
        bail!("web response has neither running state, url nor error");
    }
    Ok(parts.join(" · "))
}

fn format_pair(data: &Value, view: bool) -> Result<String> {
    let url = data
        .get("url")
        .and_then(Value::as_str)
        .context("pairing response missing url")?;
    let code = data
        .get("code")
        .and_then(Value::as_str)
        .context("pairing response missing code")?;
    let mut detail = format!("code: {}", safe_text(code));
    if view {
        detail.push_str(" · view-only");
    }
    if let Some(seconds) = data.get("expires_in").and_then(Value::as_u64) {
        detail.push_str(&format!(" · expires in {seconds}s"));
    }
    Ok(format!(
        "{}#/pair?code={}\n{detail}",
        safe_text(url),
        safe_text(code)
    ))
}

fn format_devices(data: &Value) -> Result<String> {
    let Some(devices) = data.get("devices") else {
        return Ok("No paired devices.".into());
    };
    let devices = devices
        .as_array()
        .context("web devices response is not an array")?;
    if devices.is_empty() {
        return Ok("No paired devices.".into());
    }
    let mut lines = Vec::with_capacity(devices.len());
    for device in devices {
        let id = device
            .get("id")
            .and_then(Value::as_str)
            .context("web device missing id")?;
        let mut line = safe_text(id);
        if let Some(name) = device
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        {
            line.push_str("  ");
            line.push_str(&safe_text(name));
        }
        if let Some(view) = device.get("view").and_then(Value::as_bool) {
            line.push_str(if view { "  view-only" } else { "  full" });
        }
        lines.push(line);
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn web_request(action: Action) -> Value {
        serde_json::to_value(action.request()).unwrap()
    }

    #[test]
    fn actions_build_exact_rpc_requests_and_service_launch() {
        assert_eq!(
            web_request(Action::Status),
            json!({"op": "web", "action": "status", "id": null})
        );
        assert!(!Action::Status.launch());
        assert_eq!(
            web_request(Action::Start),
            json!({"op": "web", "action": "start", "id": null})
        );
        assert!(Action::Start.launch());
        assert_eq!(
            web_request(Action::Stop),
            json!({"op": "web", "action": "stop", "id": null})
        );
        assert!(!Action::Stop.launch());
        assert_eq!(
            web_request(Action::Pair { view: false }),
            json!({"op": "web", "action": "pair", "id": null})
        );
        assert!(Action::Pair { view: false }.launch());
        assert_eq!(
            web_request(Action::Pair { view: true }),
            json!({"op": "web", "action": "pair_view", "id": null})
        );
        assert!(Action::Pair { view: true }.launch());
        assert_eq!(
            web_request(Action::Devices),
            json!({"op": "web", "action": "devices", "id": null})
        );
        assert!(!Action::Devices.launch());
        assert_eq!(
            web_request(Action::Revoke { id: "dev-1".into() }),
            json!({"op": "web", "action": "revoke", "id": "dev-1"})
        );
        assert!(!Action::Revoke { id: "dev-1".into() }.launch());
    }

    #[test]
    fn status_prints_url_and_state_or_stopped_service() {
        let reply = Reply::Web {
            data: json!({"url": "http://127.0.0.1:4321", "running": true}),
        };
        assert_eq!(
            format_reply(&reply, &Action::Status, false).unwrap(),
            "running · http://127.0.0.1:4321"
        );
        let reply = Reply::Web {
            data: json!({"url": "http://127.0.0.1:4321", "running": false}),
        };
        assert_eq!(
            format_reply(&reply, &Action::Status, false).unwrap(),
            "stopped · http://127.0.0.1:4321"
        );
        assert_eq!(
            format_reply(&Reply::stopped(), &Action::Status, false).unwrap(),
            "stopped"
        );
        let failed = Reply::Web {
            data: json!({"running": false, "error": "cannot bind port"}),
        };
        assert_eq!(
            format_reply(&failed, &Action::Status, false).unwrap(),
            "stopped · cannot bind port"
        );
    }

    #[test]
    fn pair_prints_fragment_url_raw_code_and_view_hint() {
        let reply = Reply::Web {
            data: json!({
                "url": "http://127.0.0.1:4321",
                "running": true,
                "code": "A1B2-C3D4",
                "expires_in": 300,
            }),
        };
        assert_eq!(
            format_reply(&reply, &Action::Pair { view: false }, false).unwrap(),
            "http://127.0.0.1:4321#/pair?code=A1B2-C3D4\ncode: A1B2-C3D4 · expires in 300s"
        );
        assert_eq!(
            format_reply(&reply, &Action::Pair { view: true }, false).unwrap(),
            "http://127.0.0.1:4321#/pair?code=A1B2-C3D4\ncode: A1B2-C3D4 · view-only · expires in 300s"
        );
    }

    #[test]
    fn devices_list_identity_and_access_while_revoke_names_id() {
        let reply = Reply::Web {
            data: json!({
                "url": "http://127.0.0.1:4321",
                "running": true,
                "devices": [
                    {"id": "laptop", "name": "Work Laptop", "view": false},
                    {"id": "phone", "name": "Phone", "view": true},
                ],
            }),
        };
        assert_eq!(
            format_reply(&reply, &Action::Devices, false).unwrap(),
            "laptop  Work Laptop  full\nphone  Phone  view-only"
        );
        let empty = Reply::Web {
            data: json!({"url": "http://127.0.0.1:4321", "running": true, "devices": []}),
        };
        assert_eq!(
            format_reply(&empty, &Action::Devices, false).unwrap(),
            "No paired devices."
        );
        assert_eq!(
            format_reply(&reply, &Action::Revoke { id: "phone".into() }, false).unwrap(),
            "revoked phone"
        );
    }

    #[test]
    fn json_output_keeps_the_complete_web_reply() {
        let reply = Reply::Web {
            data: json!({
                "url": "http://127.0.0.1:4321",
                "running": true,
                "devices": [{"id": "phone", "name": "Phone", "view": true}],
            }),
        };
        let value: Value =
            serde_json::from_str(&format_reply(&reply, &Action::Devices, true).unwrap()).unwrap();
        assert_eq!(value["type"], "web");
        assert_eq!(value["data"], reply_json_data());
    }

    fn reply_json_data() -> Value {
        json!({
            "url": "http://127.0.0.1:4321",
            "running": true,
            "devices": [{"id": "phone", "name": "Phone", "view": true}],
        })
    }

    #[test]
    fn control_characters_from_backend_are_neutralized() {
        let reply = Reply::Web {
            data: json!({"url": "http://x/\u{1b}[31m", "running": true}),
        };
        let output = format_reply(&reply, &Action::Status, false).unwrap();
        assert!(!output.contains('\u{1b}'));
        assert!(output.contains("http://x/\u{fffd}[31m"));
    }
}
