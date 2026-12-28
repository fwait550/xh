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
use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{fs, path::PathBuf};
use uuid::Uuid;
use xh_protocol::auth::AuthOp;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    directory: Option<String>,
    title: Option<String>,
    mode: Option<ToolMode>,
    provider: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageInput {
    mime: String,
    data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum ClientAgentOp {
    Status,
    Stop(String),
    Close(String),
    Approve { name: String, id: String },
    Deny { name: String, id: String },
}

impl ClientAgentOp {
    fn into_agent_op(self) -> Result<AgentOp> {
        match self {
            Self::Status => Ok(AgentOp::Status),
            Self::Stop(name) => {
                validate_id(&name)?;
                Ok(AgentOp::Stop(name))
            }
            Self::Close(name) => {
                validate_id(&name)?;
                Ok(AgentOp::Close(name))
            }
            Self::Approve { name, id } => {
                validate_id(&name)?;
                validate_id(&id)?;
                Ok(AgentOp::Approve { name, id })
            }
            Self::Deny { name, id } => {
                validate_id(&name)?;
                validate_id(&id)?;
                Ok(AgentOp::Deny { name, id })
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum ClientOp {
    // Empty struct variants ensure serde(deny_unknown_fields) rejects extra keys.
    List {},
    Status {},
    History {
        session: String,
        #[serde(default)]
        agent: Option<String>,
        before: Option<String>,
    },
    CompactionSummary {
        session: String,
        id: String,
    },
    Details {
        session: String,
        agent: Option<String>,
        turns: Vec<String>,
        focus: Option<crate::detail::Kind>,
    },
    Get {
        session: String,
        id: String,
    },
    Tree {
        session: String,
    },
    Agents {
        session: String,
        action: ClientAgentOp,
    },
    Create(CreateInput),
    Export {
        session: String,
    },
    Import {
        data: Value,
        target: CreateInput,
    },
    Submit {
        session: String,
        #[serde(default)]
        agent: Option<String>,
        id: String,
        prompt: String,
        #[serde(default)]
        images: Vec<ImageInput>,
        #[serde(default)]
        max_requests: Option<u32>,
    },
    Steer {
        session: String,
        #[serde(default)]
        agent: Option<String>,
        id: String,
        prompt: String,
        #[serde(default)]
        images: Vec<ImageInput>,
    },
    Withdraw {
        session: String,
        id: String,
        operation: String,
    },
    Cancel {
        session: String,
        id: String,
    },
    Compact {
        session: String,
    },
    CancelCompaction {
        session: String,
    },
    Select {
        session: String,
        choice: Choice,
    },
    SetTools {
        session: String,
        seq: u64,
        mode: ToolMode,
    },
    Navigate {
        session: String,
        seq: u64,
        target: String,
    },
    Auth {
        action: AuthOp,
    },
    Usage {
        #[serde(default)]
        provider: Option<String>,
    },
}

impl ClientOp {
    fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::List {}
                | Self::Status {}
                | Self::Usage { .. }
                | Self::History { .. }
                | Self::Details { .. }
                | Self::CompactionSummary { .. }
                | Self::Get { .. }
                | Self::Tree { .. }
                | Self::Agents {
                    action: ClientAgentOp::Status,
                    ..
                }
        )
    }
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

/// Map one authenticated browser operation to a protocol request.
///
/// `view` is an explicit server-side authorization decision: a view-only
/// device may only map non-streaming read operations. Controls, mutations,
/// streaming subscriptions, administration, provider changes and deletion
/// are always rejected.
pub(super) async fn request(profile: &Profile, input: Value, view: bool) -> Result<Request> {
    let op_name = input
        .as_object()
        .and_then(|fields| fields.get("op"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let op: ClientOp = serde_json::from_value(input).map_err(|err| {
        if let Some(name) = op_name.as_deref()
            && err
                .to_string()
                .starts_with(&format!("unknown variant `{name}`"))
        {
            anyhow!("operation not allowed: {name}")
        } else {
            anyhow::Error::new(err).context("invalid request fields")
        }
    })?;
    let op_label = op_name.as_deref().unwrap_or("unknown");
    if view {
        ensure!(
            op.is_read_only(),
            "view-only devices cannot use operation: {op_label}"
        );
    }

    let request = match op {
        ClientOp::List {} => Request::List,
        ClientOp::Status {} => Request::Status,
        ClientOp::History {
            session,
            agent,
            before,
        } => Request::History {
            session,
            agent,
            before,
        },
        ClientOp::CompactionSummary { session, id } => Request::CompactionSummary { session, id },
        ClientOp::Details {
            session,
            agent,
            turns,
            focus,
        } => Request::Details {
            session,
            agent,
            turns,
            focus,
        },
        ClientOp::Get { session, id } => Request::Get { session, id },
        ClientOp::Tree { session } => Request::Tree { session },
        ClientOp::Agents { session, action } => Request::Agents {
            session,
            action: action.into_agent_op()?,
        },
        ClientOp::Create(input) => Request::Create(create_init(profile, input)?),
        ClientOp::Export { session } => Request::Export { session },
        ClientOp::Import { data, target } => Request::Import {
            init: create_init(profile, target)?,
            data,
        },
        ClientOp::Submit {
            session,
            agent,
            id,
            prompt,
            images,
            max_requests,
        } => Request::Submit {
            route: trusted_route(profile)?,
            session,
            agent,
            id,
            prompt,
            images: parse_images(images)?,
            max_requests,
        },
        ClientOp::Steer {
            session,
            agent,
            id,
            prompt,
            images,
        } => Request::Steer {
            route: trusted_route(profile)?,
            session,
            agent,
            id,
            prompt,
            images: parse_images(images)?,
        },
        ClientOp::Withdraw {
            session,
            id,
            operation,
        } => Request::Withdraw {
            session,
            id,
            operation,
        },
        ClientOp::Cancel { session, id } => Request::Cancel { session, id },
        ClientOp::Compact { session } => Request::Compact { session },
        ClientOp::CancelCompaction { session } => Request::CancelCompaction { session },
        ClientOp::Select { session, choice } => {
            let profile_dir = profile.dir.clone();
            let resolved = choice.clone();
            let route = tokio::task::spawn_blocking(move || {
                let provider = crate::provider::Provider::load(&profile_dir, false)?;
                provider.resolve_choice_any(&resolved)?;
                provider.route().cloned().context(CONFIGURE_MODEL)
            })
            .await??;
            Request::Select {
                session,
                route,
                choice,
            }
        }
        ClientOp::SetTools { session, seq, mode } => {
            ensure!(
                ToolMode::CHOICES.contains(&mode),
                "mode must be one of: read, edit, full"
            );
            let route = trusted_route(profile)?.context(CONFIGURE_MODEL)?;
            Request::SetTools {
                session,
                route,
                seq,
                mode,
            }
        }
        ClientOp::Navigate {
            session,
            seq,
            target,
        } => Request::Navigate {
            session,
            seq,
            target,
        },
        ClientOp::Auth { action } => Request::Auth { action },
        ClientOp::Usage { provider } => Request::Usage { provider },
    };

    if view {
        ensure!(
            is_read_only(&request),
            "view-only devices cannot use operation: {op_label}"
        );
    }
    request.validate().context("invalid request")?;
    Ok(request)
}

/// Check the read-only classification independently of the dispatch match.
fn is_read_only(request: &Request) -> bool {
    match request {
        Request::List
        | Request::Status
        | Request::Usage { .. }
        | Request::History { .. }
        | Request::Details { .. }
        | Request::CompactionSummary { .. }
        | Request::Get { .. }
        | Request::Tree { .. } => true,
        Request::Agents { action, .. } => matches!(action, AgentOp::Status),
        _ => false,
    }
}

/// Load the provider route from trusted profile configuration. Browser input
/// never contributes a route, provider endpoint, environment or credentials.
fn trusted_route(profile: &Profile) -> Result<Option<crate::protocol::Route>> {
    Ok(session_settings(&profile.dir)?.0)
}

fn create_init(profile: &Profile, input: CreateInput) -> Result<NewSession> {
    let (default_route, default_mode) = session_settings(&profile.dir)?;
    let route = match input.provider {
        Some(provider) => {
            validate_id(&provider)?;
            Some(crate::provider::named_route(&profile.dir, &provider)?)
        }
        None => default_route,
    };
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
                agent: None,
                before: Some("turn_1".into())
            }
        );
        assert_eq!(
            request(
                &profile,
                json!({"op": "history", "session": "s1", "agent": "worker", "before": "aid-1"}),
                true
            )
            .await
            .unwrap(),
            Request::History {
                session: "s1".into(),
                agent: Some("worker".into()),
                before: Some("aid-1".into())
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
            request(
                &profile,
                json!({"op":"compaction_summary", "session":"s1", "id":"m1"}),
                true
            )
            .await
            .unwrap(),
            Request::CompactionSummary {
                session: "s1".into(),
                id: "m1".into()
            }
        );
        assert!(
            request(
                &profile,
                json!({"op":"compaction_summary", "session":"s1", "id":"../bad"}),
                true
            )
            .await
            .is_err()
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
            let err = request(&profile, input, false).await.unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("operation not allowed: {op}")),
                "{op}: {err}"
            );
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
                agent: None,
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
                agent: None,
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
                agent: None,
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

    #[tokio::test]
    async fn auth_op_requires_control_device_and_create_accepts_provider() {
        let dir = tempfile::tempdir().unwrap();
        let profile = profile(dir.path());
        let project = tempfile::tempdir().unwrap();

        // View-only device is rejected for auth.
        let err = request(
            &profile,
            json!({"op": "auth", "action": {"kind": "status"}}),
            true,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("view-only devices cannot use operation: auth"),
            "{err}"
        );

        // Control device maps auth op cleanly.
        assert_eq!(
            request(
                &profile,
                json!({"op": "auth", "action": {"kind": "status"}}),
                false,
            )
            .await
            .unwrap(),
            Request::Auth {
                action: AuthOp::Status,
            }
        );

        // Create with explicit non-default provider resolves named_route with selected_from.
        std::fs::write(
            dir.path().join("models.json"),
            json!({
                "providers": {
                    "primary": {
                        "base_url": "https://primary.example/v1",
                        "model_metadata": {"m1": {}}
                    },
                    "secondary": {
                        "protocol": "openai-responses",
                        "base_url": "https://secondary.example/v1",
                        "model_metadata": {"m2": {}}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            json!({"provider": "primary", "mode": "read"}).to_string(),
        )
        .unwrap();

        let created = request(
            &profile,
            json!({
                "op": "create",
                "directory": project.path(),
                "provider": "secondary",
                "mode": "read"
            }),
            false,
        )
        .await
        .unwrap();
        let Request::Create(init) = created else {
            panic!("expected create");
        };
        let route = init.route.unwrap();
        assert_eq!(route.provider, "secondary");
        assert_eq!(route.selected_from.as_deref(), Some("primary"));
        assert_eq!(route.model, "m2");
        assert_eq!(route.endpoint, "https://secondary.example/v1/responses");

        // Invalid provider ID is rejected.
        assert!(
            request(
                &profile,
                json!({"op": "create", "provider": "../bad"}),
                false,
            )
            .await
            .is_err()
        );
    }
}
