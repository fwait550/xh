//! Safe mapping of browser JSON operations to trusted protocol requests.
//!
//! The browser never supplies a provider route, workspace identity, custom
//! provider definition, or environment. Those values are assembled here from
//! server-side profile data and checked before the request leaves the process.

use crate::protocol::{
    AgentOp, Choice, DEFAULT_TITLE, ImageData, NewSession, Request, ToolMode, Workspace,
    validate_id,
};
use crate::provider::{CONFIGURE_MODEL, session_settings};
use crate::transport::Profile;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{fs, path::PathBuf};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionInput {
    session: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryInput {
    session: String,
    before: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DetailsInput {
    session: String,
    agent: Option<String>,
    turns: Vec<String>,
    focus: Option<crate::detail::Kind>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    session: String,
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    directory: Option<String>,
    title: Option<String>,
    mode: Option<ToolMode>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitInput {
    session: String,
    id: String,
    prompt: String,
    #[serde(default)]
    images: Vec<ImageInput>,
    #[serde(default)]
    max_requests: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageInput {
    mime: String,
    data: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SteerInput {
    session: String,
    id: String,
    prompt: String,
    #[serde(default)]
    images: Vec<ImageInput>,
}

fn parse_images(images: Vec<ImageInput>) -> Result<Vec<ImageData>> {
    images
        .into_iter()
        .map(|image| {
            ensure!(!image.mime.is_empty(), "image mime cannot be empty");
            ensure!(!image.data.is_empty(), "image data cannot be empty");
            Ok(ImageData {
                mime: image.mime,
                data: image.data,
            })
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WithdrawInput {
    session: String,
    id: String,
    operation: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelInput {
    session: String,
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetToolsInput {
    session: String,
    seq: u64,
    mode: ToolMode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectInput {
    session: String,
    choice: Choice,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NavigateInput {
    session: String,
    seq: u64,
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentsInput {
    session: String,
    action: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentRefInput {
    name: String,
    id: String,
}

/// Map one authenticated browser operation to a protocol request.
///
/// `view` is an explicit server-side authorization decision: a view-only
/// device may only map non-streaming read operations. Controls, mutations,
/// streaming subscriptions, administration, provider changes and deletion
/// are always rejected.
pub(super) async fn request(profile: &Profile, input: Value, view: bool) -> Result<Request> {
    let Value::Object(mut fields) = input else {
        bail!("request must be a JSON object");
    };
    let op = match fields.remove("op") {
        Some(Value::String(op)) if !op.is_empty() => op,
        Some(Value::String(_)) => bail!("op cannot be empty"),
        Some(_) => bail!("op must be a string"),
        None => bail!("missing op"),
    };
    let body = Value::Object(fields);

    let request = match op.as_str() {
        // Non-streaming, read-only operations.
        "list" => {
            let _: Empty = parse(body)?;
            Request::List
        }
        "status" => {
            let _: Empty = parse(body)?;
            Request::Status
        }
        "history" => {
            let input: HistoryInput = parse(body)?;
            Request::History {
                session: input.session,
                before: input.before,
            }
        }
        "details" => {
            let input: DetailsInput = parse(body)?;
            Request::Details {
                session: input.session,
                agent: input.agent,
                turns: input.turns,
                focus: input.focus,
            }
        }
        "get" => {
            let input: GetInput = parse(body)?;
            Request::Get {
                session: input.session,
                id: input.id,
            }
        }
        "tree" => {
            let input: SessionInput = parse(body)?;
            Request::Tree {
                session: input.session,
            }
        }
        "agents" => {
            let input: AgentsInput = parse(body)?;
            let action = parse_agent_action(input.action)?;
            Request::Agents {
                session: input.session,
                action,
            }
        }

        // Control operations: never available to a view-only device.
        "create" => {
            deny_view(view, &op)?;
            let input: CreateInput = parse(body)?;
            Request::Create(create_init(profile, input)?)
        }
        "export" => {
            deny_view(view, &op)?;
            let input: SessionInput = parse(body)?;
            Request::Export {
                session: input.session,
            }
        }
        "import" => {
            deny_view(view, &op)?;
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Import {
                data: Value,
                target: CreateInput,
            }
            let input: Import = parse(body)?;
            Request::Import {
                init: create_init(profile, input.target)?,
                data: input.data,
            }
        }
        "submit" => {
            deny_view(view, &op)?;
            let input: SubmitInput = parse(body)?;
            Request::Submit {
                route: trusted_route(profile)?,
                session: input.session,
                id: input.id,
                prompt: input.prompt,
                images: parse_images(input.images)?,
                max_requests: input.max_requests,
            }
        }
        "steer" => {
            deny_view(view, &op)?;
            let input: SteerInput = parse(body)?;
            Request::Steer {
                route: trusted_route(profile)?,
                session: input.session,
                id: input.id,
                prompt: input.prompt,
                images: parse_images(input.images)?,
            }
        }
        "withdraw" => {
            deny_view(view, &op)?;
            let input: WithdrawInput = parse(body)?;
            Request::Withdraw {
                session: input.session,
                id: input.id,
                operation: input.operation,
            }
        }
        "cancel" => {
            deny_view(view, &op)?;
            let input: CancelInput = parse(body)?;
            Request::Cancel {
                session: input.session,
                id: input.id,
            }
        }
        "compact" => {
            deny_view(view, &op)?;
            let input: SessionInput = parse(body)?;
            Request::Compact {
                session: input.session,
            }
        }
        "cancel_compaction" => {
            deny_view(view, &op)?;
            let input: SessionInput = parse(body)?;
            Request::CancelCompaction {
                session: input.session,
            }
        }
        "select" => {
            deny_view(view, &op)?;
            let input: SelectInput = parse(body)?;
            let profile_dir = profile.dir.clone();
            let choice = input.choice.clone();
            let route = tokio::task::spawn_blocking(move || {
                let provider = crate::provider::Provider::load(&profile_dir, false)?;
                provider.resolve_choice(&choice)?;
                provider.route().cloned().context(CONFIGURE_MODEL)
            })
            .await??;
            Request::Select {
                session: input.session,
                route,
                choice: input.choice,
            }
        }
        "set_tools" => {
            deny_view(view, &op)?;
            let input: SetToolsInput = parse(body)?;
            ensure!(
                ToolMode::CHOICES.contains(&input.mode),
                "mode must be one of: read, edit, full"
            );
            let route = trusted_route(profile)?.context(CONFIGURE_MODEL)?;
            Request::SetTools {
                session: input.session,
                route,
                seq: input.seq,
                mode: input.mode,
            }
        }
        "navigate" => {
            deny_view(view, &op)?;
            let input: NavigateInput = parse(body)?;
            Request::Navigate {
                session: input.session,
                seq: input.seq,
                target: input.target,
            }
        }

        // Everything else is deliberately closed. In particular this rejects
        // server/admin mutations, deletion, streaming/subscription operations,
        // client-provided start configuration, and the gateway's own RPCs.
        _ => bail!("operation not allowed: {op}"),
    };

    if view {
        ensure!(
            is_read_only(&request),
            "view-only devices cannot use operation: {op}"
        );
    }
    request.validate().context("invalid request")?;
    Ok(request)
}

fn deny_view(view: bool, op: &str) -> Result<()> {
    ensure!(!view, "view-only devices cannot use operation: {op}");
    Ok(())
}

/// Check the read-only classification independently of the dispatch match.
fn is_read_only(request: &Request) -> bool {
    match request {
        Request::List
        | Request::Status
        | Request::History { .. }
        | Request::Details { .. }
        | Request::Get { .. }
        | Request::Tree { .. } => true,
        Request::Agents { action, .. } => matches!(action, AgentOp::Status),
        _ => false,
    }
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).context("invalid request fields")
}

/// Load the provider route from trusted profile configuration. Browser input
/// never contributes a route, provider endpoint, environment or credentials.
fn trusted_route(profile: &Profile) -> Result<Option<crate::protocol::Route>> {
    Ok(session_settings(&profile.dir)?.0)
}

fn parse_agent_action(value: Value) -> Result<AgentOp> {
    match value {
        Value::String(action) if action == "status" => Ok(AgentOp::Status),
        Value::Object(fields) if fields.len() == 1 => {
            let (action, value) = fields.into_iter().next().context("missing agent action")?;
            match action.as_str() {
                "stop" => {
                    let name = parse::<String>(value)?;
                    validate_id(&name)?;
                    Ok(AgentOp::Stop(name))
                }
                "close" => {
                    let name = parse::<String>(value)?;
                    validate_id(&name)?;
                    Ok(AgentOp::Close(name))
                }
                "approve" => {
                    let input: AgentRefInput = parse(value)?;
                    validate_id(&input.name)?;
                    validate_id(&input.id)?;
                    Ok(AgentOp::Approve {
                        name: input.name,
                        id: input.id,
                    })
                }
                "deny" => {
                    let input: AgentRefInput = parse(value)?;
                    validate_id(&input.name)?;
                    validate_id(&input.id)?;
                    Ok(AgentOp::Deny {
                        name: input.name,
                        id: input.id,
                    })
                }
                other => bail!("agent action not allowed: {other}"),
            }
        }
        _ => bail!("invalid agent action"),
    }
}

fn create_init(profile: &Profile, input: CreateInput) -> Result<NewSession> {
    let (route, default_mode) = session_settings(&profile.dir)?;
    ensure!(route.is_some() || input.mode.is_none(), "{CONFIGURE_MODEL}");
    // A host without a configured provider can still import text history in off mode.
    let mode = match input.mode {
        Some(mode) => {
            ensure!(
                ToolMode::CHOICES.contains(&mode),
                "mode must be one of: read, edit, full"
            );
            mode
        }
        None => default_mode,
    };
    let title = input.title.unwrap_or_else(|| DEFAULT_TITLE.to_owned());

    let root = match input.directory {
        Some(directory) => {
            let path = PathBuf::from(directory);
            ensure!(path.is_absolute(), "directory must be absolute");
            fs::canonicalize(&path).context("invalid directory")?
        }
        None => fs::canonicalize(std::env::current_dir()?).context("invalid working directory")?,
    };
    ensure!(
        fs::metadata(&root)
            .map(|meta| meta.is_dir())
            .unwrap_or(false),
        "directory is not a directory"
    );

    let (workspace, directory) = if ToolMode::CHOICES.contains(&mode) {
        (Some(Workspace::at(root, mode)?), None)
    } else {
        (None, Some(root))
    };
    Ok(NewSession {
        session: Uuid::new_v4().simple().to_string(),
        title,
        route,
        workspace,
        directory,
        choice: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{AgentOp, ToolMode};
    use serde_json::json;
    use std::path::Path;

    // Request intentionally does not implement PartialEq outside tests; compare
    // protocol values by their stable Debug representation here.
    macro_rules! assert_eq {
        ($left:expr, $right:expr $(,)?) => {{
            let left = format!("{:?}", $left);
            let right = format!("{:?}", $right);
            std::assert_eq!(left, right);
        }};
    }

    fn profile(dir: &Path) -> Profile {
        Profile {
            dir: dir.to_owned(),
        }
    }

    fn empty_profile() -> (tempfile::TempDir, Profile) {
        let dir = tempfile::tempdir().unwrap();
        let profile = profile(dir.path());
        (dir, profile)
    }

    #[tokio::test]
    async fn maps_all_safe_read_operations() {
        let (_dir, profile) = empty_profile();
        assert_eq!(
            request(&profile, json!({"op": "list"}), true)
                .await
                .unwrap(),
            Request::List
        );
        assert_eq!(
            request(&profile, json!({"op": "status"}), true)
                .await
                .unwrap(),
            Request::Status
        );
        assert_eq!(
            request(
                &profile,
                json!({"op": "history", "session": "s1", "before": "turn_1"}),
                true
            )
            .await
            .unwrap(),
            Request::History {
                session: "s1".into(),
                before: Some("turn_1".into())
            }
        );
        assert_eq!(
            request(
                &profile,
                json!({
                    "op": "details",
                    "session": "s1",
                    "agent": "worker-1",
                    "turns": ["turn_1", "turn_2"],
                    "focus": {"Result": 0}
                }),
                true
            )
            .await
            .unwrap(),
            Request::Details {
                session: "s1".into(),
                agent: Some("worker-1".into()),
                turns: vec!["turn_1".into(), "turn_2".into()],
                focus: Some(crate::detail::Kind::Result(0))
            }
        );
        for invalid in [
            json!({"op": "details", "session": "s1", "turns": []}),
            json!({"op": "details", "session": "s1", "turns": (0..65).map(|i| format!("t{i}")).collect::<Vec<_>>()}),
            json!({"op": "details", "session": "s1", "turns": ["turn_1"], "focus": {"Call": -1}}),
            json!({"op": "details", "session": "s1", "turns": ["turn_1"], "extra": true}),
        ] {
            assert!(request(&profile, invalid, true).await.is_err());
        }
        assert_eq!(
            request(
                &profile,
                json!({"op": "get", "session": "s1", "id": "turn_1"}),
                true
            )
            .await
            .unwrap(),
            Request::Get {
                session: "s1".into(),
                id: "turn_1".into()
            }
        );
        assert_eq!(
            request(&profile, json!({"op": "tree", "session": "s1"}), true)
                .await
                .unwrap(),
            Request::Tree {
                session: "s1".into()
            }
        );
        assert_eq!(
            request(
                &profile,
                json!({"op": "agents", "session": "s1", "action": "status"}),
                true
            )
            .await
            .unwrap(),
            Request::Agents {
                session: "s1".into(),
                action: AgentOp::Status
            }
        );
    }

    #[tokio::test]
    async fn view_is_strictly_read_only() {
        let (_dir, profile) = empty_profile();
        let mut controls = vec![
            json!({"op": "create"}),
            json!({"op": "submit", "session": "s1", "id": "m1", "prompt": "hi"}),
            json!({"op": "steer", "session": "s1", "id": "m1", "prompt": "hi"}),
            json!({"op": "withdraw", "session": "s1", "id": "m1", "operation": "x"}),
            json!({"op": "cancel", "session": "s1", "id": "m1"}),
            json!({"op": "compact", "session": "s1"}),
            json!({"op": "cancel_compaction", "session": "s1"}),
            json!({"op": "select", "session": "s1", "choice": {"model": "m"}}),
            json!({"op": "set_tools", "session": "s1", "seq": 1, "mode": "read"}),
            json!({"op": "navigate", "session": "s1", "seq": 1, "target": "root"}),
            json!({"op": "agents", "session": "s1", "action": "status"}),
        ];
        // The final entry is read-only; all earlier entries must fail.
        let last = controls.pop().unwrap();
        for control in controls {
            assert!(request(&profile, control, true).await.is_err());
        }
        assert!(request(&profile, last, true).await.is_ok());
        for action in [
            json!({"stop": "worker-1"}),
            json!({"close": "worker-1"}),
            json!({"approve": {"name": "worker-1", "id": "req-1"}}),
            json!({"deny": {"name": "worker-1", "id": "req-1"}}),
        ] {
            let control = json!({"op": "agents", "session": "s1", "action": action});
            assert!(request(&profile, control, true).await.is_err());
        }
    }

    #[tokio::test]
    async fn rejects_closed_and_unknown_operations() {
        let (_dir, profile) = empty_profile();
        for op in [
            "start",
            "delete",
            "browse",
            "watch",
            "observe",
            "refresh_models",
            "stop",
            "web",
            "server",
            "admin",
            "subscription",
            "pair",
            "unknown",
        ] {
            let input = json!({"op": op, "session": "s1", "id": "x"});
            assert!(request(&profile, input, false).await.is_err(), "{op}");
            let input = json!({"op": op});
            assert!(request(&profile, input, false).await.is_err(), "{op}");
        }
        assert!(request(&profile, json!([]), false).await.is_err());
        assert!(request(&profile, json!({}), false).await.is_err());
        assert!(request(&profile, json!({"op": 1}), false).await.is_err());
    }

    #[tokio::test]
    async fn rejects_untrusted_fields_including_route_and_environment() {
        let (_dir, profile) = empty_profile();
        for (input, view) in [
            (json!({"op": "list", "route": null}), false),
            (json!({"op": "list", "extra": true}), false),
            (json!({"op": "status", "env": {}}), false),
            (
                json!({"op": "submit", "session": "s1", "id": "m1", "prompt": "hi",
                       "route": {"provider": "custom"}}),
                false,
            ),
            (
                json!({"op": "submit", "session": "s1", "id": "m1", "prompt": "hi",
                       "provider": "custom"}),
                false,
            ),
            (
                json!({"op": "create", "session": "chosen", "route": null}),
                false,
            ),
            (json!({"op": "create", "workspace": {"root": "/"}}), false),
            (
                json!({"op": "cancel_compaction", "session": "s1", "route": null}),
                false,
            ),
            (
                json!({"op": "create", "choice": {"model": "custom"}}),
                false,
            ),
            (
                json!({"op": "agents", "session": "s1",
                       "action": {"approve": {"name": "w", "id": "r", "route": "x"}}}),
                false,
            ),
        ] {
            assert!(request(&profile, input, view).await.is_err());
        }
    }

    #[tokio::test]
    async fn validates_agent_references() {
        let (_dir, profile) = empty_profile();
        for action in [
            json!({"stop": ""}),
            json!({"stop": "../bad"}),
            json!({"close": "bad name"}),
            json!({"approve": {"name": "worker-1", "id": ""}}),
            json!({"deny": {"name": "..", "id": "req-1"}}),
            json!({"unknown": "worker-1"}),
            json!({"status": "extra"}),
        ] {
            let input = json!({"op": "agents", "session": "s1", "action": action});
            assert!(request(&profile, input, false).await.is_err());
        }
        for (action, expected) in [
            (json!("status"), AgentOp::Status),
            (
                json!({"stop": "worker-1"}),
                AgentOp::Stop("worker-1".into()),
            ),
            (
                json!({"close": "worker-1"}),
                AgentOp::Close("worker-1".into()),
            ),
            (
                json!({"approve": {"name": "worker-1", "id": "req-1"}}),
                AgentOp::Approve {
                    name: "worker-1".into(),
                    id: "req-1".into(),
                },
            ),
            (
                json!({"deny": {"name": "worker-1", "id": "req-1"}}),
                AgentOp::Deny {
                    name: "worker-1".into(),
                    id: "req-1".into(),
                },
            ),
        ] {
            let input = json!({"op": "agents", "session": "s1", "action": action});
            assert_eq!(
                request(&profile, input, false).await.unwrap(),
                Request::Agents {
                    session: "s1".into(),
                    action: expected,
                }
            );
        }
    }

    #[tokio::test]
    async fn create_assembles_trusted_init_and_random_id() {
        let dir = tempfile::tempdir().unwrap();
        let profile = profile(dir.path());
        let project = tempfile::tempdir().unwrap();
        let disabled = request(
            &profile,
            json!({
                "op": "create",
                "directory": project.path(),
                "title": "Work",
                "mode": "off"
            }),
            false,
        )
        .await;
        // Explicitly disabling tools is not offered through the web API.
        assert!(disabled.is_err());

        let mapped = request(
            &profile,
            json!({"op": "create", "directory": project.path(), "title": "Work"}),
            false,
        )
        .await
        .unwrap();
        let Request::Create(init) = mapped else {
            panic!("expected create");
        };
        assert_eq!(init.title, "Work");
        assert!(init.workspace.is_none());
        assert_eq!(
            init.directory.as_deref(),
            Some(project.path().canonicalize().unwrap().as_path())
        );
        assert!(init.route.is_none());
        assert!(init.choice.is_none());
        assert_eq!(init.session.len(), 32);
        assert!(init.session.bytes().all(|b| b.is_ascii_hexdigit()));

        let again = request(
            &profile,
            json!({"op": "create", "directory": project.path(), "title": "Work"}),
            false,
        )
        .await
        .unwrap();
        let Request::Create(other) = again else {
            panic!("expected create");
        };
        assert_ne!(init.session, other.session);
    }

    #[tokio::test]
    async fn create_rejects_bad_directory_and_mode() {
        let (_dir, profile) = empty_profile();
        assert!(
            request(
                &profile,
                json!({"op": "create", "directory": "relative"}),
                false
            )
            .await
            .is_err()
        );
        assert!(
            request(
                &profile,
                json!({"op": "create", "directory": "/definitely/not/here"}),
                false
            )
            .await
            .is_err()
        );
        assert!(
            request(&profile, json!({"op": "create", "mode": "off"}), false)
                .await
                .is_err()
        );
        assert!(
            request(&profile, json!({"op": "create", "mode": "edit"}), false)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn controls_use_trusted_route_and_validate() {
        let loopback = crate::support::Loopback::start::<0>([]);
        let dir = tempfile::tempdir().unwrap();
        loopback.configure(dir.path());
        let profile = profile(dir.path());
        let route = crate::provider::Provider::load(&profile.dir, false)
            .unwrap()
            .route()
            .cloned()
            .unwrap();

        let submit = request(
            &profile,
            json!({"op": "submit", "session": "s1", "id": "m1", "prompt": "hello"}),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            submit,
            Request::Submit {
                route: Some(route.clone()),
                session: "s1".into(),
                id: "m1".into(),
                prompt: "hello".into(),
                images: vec![],
                max_requests: None
            }
        );

        let steer = request(
            &profile,
            json!({"op": "steer", "session": "s1", "id": "m1", "prompt": "go"}),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            steer,
            Request::Steer {
                route: Some(route.clone()),
                session: "s1".into(),
                id: "m1".into(),
                prompt: "go".into(),
                images: vec![],
            }
        );

        let steer_with_image = request(
            &profile,
            json!({
                "op": "steer",
                "session": "s1",
                "id": "m2",
                "prompt": "",
                "images": [{"mime": "image/png", "data": "AAAA"}]
            }),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            steer_with_image,
            Request::Steer {
                route: Some(route.clone()),
                session: "s1".into(),
                id: "m2".into(),
                prompt: "".into(),
                images: vec![ImageData {
                    mime: "image/png".into(),
                    data: "AAAA".into(),
                }],
            }
        );
        assert!(
            request(
                &profile,
                json!({
                    "op": "steer",
                    "session": "s1",
                    "id": "m3",
                    "prompt": "",
                    "images": [{"mime": "", "data": "AAAA"}]
                }),
                false,
            )
            .await
            .is_err()
        );

        let tools = request(
            &profile,
            json!({"op": "set_tools", "session": "s1", "seq": 2, "mode": "edit"}),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            tools,
            Request::SetTools {
                session: "s1".into(),
                route: route.clone(),
                seq: 2,
                mode: ToolMode::Edit
            }
        );

        let cancel_compaction = request(
            &profile,
            json!({"op": "cancel_compaction", "session": "s1"}),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            cancel_compaction,
            Request::CancelCompaction {
                session: "s1".into()
            }
        );

        let select = request(
            &profile,
            json!({"op": "select", "session": "s1", "choice": {"model": "loopback-test"}}),
            false,
        )
        .await
        .unwrap();
        assert!(matches!(select, Request::Select { route: r, .. } if r == route));

        assert!(
            request(
                &profile,
                json!({"op": "select", "session": "s1", "choice": {"model": "missing"}}),
                false
            )
            .await
            .is_err()
        );
        assert!(
            request(
                &profile,
                json!({"op": "set_tools", "session": "s1", "seq": 2, "mode": "off"}),
                false
            )
            .await
            .is_err()
        );
        assert!(
            request(
                &profile,
                json!({"op": "submit", "session": "../bad", "id": "m1", "prompt": "hi"}),
                false
            )
            .await
            .is_err()
        );
        assert!(
            request(
                &profile,
                json!({"op": "submit", "session": "s1", "id": "m1", "prompt": "  "}),
                false
            )
            .await
            .is_err()
        );

        let create = request(
            &profile,
            json!({"op": "create", "directory": dir.path(), "mode": "read"}),
            false,
        )
        .await
        .unwrap();
        let Request::Create(init) = create else {
            panic!("expected create");
        };
        assert_eq!(init.route, Some(route));
        assert_eq!(
            init.workspace.as_ref().map(|w| w.mode),
            Some(ToolMode::Read)
        );
        assert!(init.directory.is_none());
        assert_eq!(init.title, DEFAULT_TITLE);
    }

    #[tokio::test]
    async fn maps_controls_without_inventing_routes() {
        let (_dir, profile) = empty_profile();
        assert_eq!(
            request(
                &profile,
                json!({"op": "navigate", "session": "s1", "seq": 3, "target": "root"}),
                false
            )
            .await
            .unwrap(),
            Request::Navigate {
                session: "s1".into(),
                seq: 3,
                target: "root".into()
            }
        );
        let withdraw = request(
            &profile,
            json!({"op": "withdraw", "session": "s1", "id": "m1", "operation": "op-1"}),
            false,
        )
        .await
        .unwrap();
        assert!(matches!(withdraw, Request::Withdraw { .. }));
        let cancel = request(
            &profile,
            json!({"op": "cancel", "session": "s1", "id": "m1"}),
            false,
        )
        .await
        .unwrap();
        assert!(matches!(cancel, Request::Cancel { .. }));
        let compact = request(&profile, json!({"op": "compact", "session": "s1"}), false)
            .await
            .unwrap();
        assert_eq!(
            compact,
            Request::Compact {
                session: "s1".into()
            }
        );
        // Submit without configured provider can still map with no route.
        let submit = request(
            &profile,
            json!({"op": "submit", "session": "s1", "id": "m1", "prompt": "hi"}),
            false,
        )
        .await
        .unwrap();
        assert!(matches!(submit, Request::Submit { route: None, .. }));
        // Controls that require a route fail when no provider exists.
        assert!(
            request(
                &profile,
                json!({"op": "set_tools", "session": "s1", "seq": 1, "mode": "read"}),
                false
            )
            .await
            .is_err()
        );
        assert!(
            request(
                &profile,
                json!({"op": "cancel_compaction", "session": "../bad"}),
                false
            )
            .await
            .is_err()
        );
        assert!(
            request(
                &profile,
                json!({"op": "select", "session": "s1", "choice": {"model": "m"}}),
                false
            )
            .await
            .is_err()
        );
    }
}
