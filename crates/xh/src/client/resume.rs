//! Keep the current subscription until the replacement has a snapshot and ready frame.
use super::{Profile, Reply, Request, Terminal, rpc, subscribe, watch};
use crate::{
    protocol::{NewSession, Snapshot},
    ui::{Pick, Picker},
};
use anyhow::{Context, Result, bail};
use tokio::sync::mpsc;

pub(super) struct Attached {
    pub state: Snapshot,
    pub created: bool,
    pub rx: mpsc::Receiver<Result<Reply>>,
    pub initial: Vec<Reply>,
}
impl Attached {
    pub async fn fresh(
        profile: &Profile,
        terminal: &Terminal,
        current: &Snapshot,
        active: Option<&str>,
        selected: Option<&str>,
    ) -> Result<Self> {
        let route = match selected.or(active) {
            Some(name) => Some(crate::provider::named_route(&profile.dir, name)?),
            None => crate::provider::session_settings(&profile.dir)?.0,
        };
        // Carry the exact workspace identity, including permissions, across /resume.
        // Directory metadata alone never enables tools.
        let workspace = terminal.workspace().cloned();
        let directory = terminal.directory().map(ToOwned::to_owned).or_else(|| {
            if workspace.is_none() {
                std::env::current_dir().ok()
            } else {
                None
            }
        });
        let session = crate::new_id();
        let start = NewSession {
            session: session.clone(),
            title: crate::protocol::DEFAULT_TITLE.into(),
            route,
            workspace,
            directory,
            choice: if selected.is_some() || active.is_none() {
                None
            } else {
                current.choice.clone()
            },
        };
        Self::open(profile, &session, Some(start)).await
    }

    pub async fn open(profile: &Profile, id: &str, start: Option<NewSession>) -> Result<Self> {
        let created = start.is_some();
        let mut rx = watch(profile, id, None, true, start);
        let Reply::Snapshot { session: state } = rx.recv().await.context("session closed")?? else {
            bail!("missing initial snapshot")
        };
        let mut initial = Vec::new();
        loop {
            let frame = rx.recv().await.context("session closed before ready")??;
            let ready = matches!(frame, Reply::Ready { .. });
            initial.push(frame);
            if ready {
                return Ok(Self {
                    rx,
                    state,
                    initial,
                    created,
                });
            }
        }
    }
}

pub(super) enum Selection {
    Cancel,
    Exit,
    Open(Attached),
}

pub(super) struct Browser {
    updates: mpsc::Receiver<Result<Reply>>,
    sessions: Vec<crate::protocol::Summary>,
}

impl Browser {
    pub async fn open(profile: &Profile) -> Result<Self> {
        let mut updates = subscribe(profile, Request::Browse, true);
        let rows = updates.recv().await.context("session browser closed")??;
        let Reply::Sessions { sessions } = rows else {
            return Err(browser_error(rows));
        };
        Ok(Self { updates, sessions })
    }

    pub async fn choose(
        mut self,
        profile: &Profile,
        terminal: &mut Terminal,
        current: Option<&str>,
    ) -> Result<Selection> {
        // A new session has a project but no entry in history yet.
        let cwd = terminal
            .workspace()
            .map(|ws| ws.root.clone())
            .or_else(|| terminal.directory().map(ToOwned::to_owned))
            .or_else(|| std::env::current_dir().ok());
        let mut picker = Picker::new(self.sessions, current, cwd);
        loop {
            terminal.draw_picker(&picker)?;
            let pick = tokio::select! {
                update = self.updates.recv() => {
                    match update.context("session browser closed")?? {
                        Reply::Sessions { sessions } => picker.refresh(sessions),
                        other => return Err(browser_error(other)),
                    }
                    continue;
                }
                action = terminal.picker_event(&mut picker) => action?,
            };
            match pick {
                Pick::Ignore | Pick::Redraw => (),
                Pick::Cancel => return Ok(Selection::Cancel),
                Pick::Exit => return Ok(Selection::Exit),
                Pick::Open(id) if current == Some(id.as_str()) => return Ok(Selection::Cancel),
                Pick::Open(id) => match Attached::open(profile, &id, None).await {
                    Ok(next) => return Ok(Selection::Open(next)),
                    Err(e) => picker.notice = e.to_string(),
                },
                Pick::Delete(session, seq) => {
                    let result = rpc(
                        profile,
                        Request::Delete {
                            session: session.clone(),
                            seq,
                        },
                        false,
                    )
                    .await;
                    match result {
                        Ok(Reply::Deleted { session: id }) if id == session => {
                            terminal.forget(&id);
                            picker.removed(&id);
                        }
                        Err(e) => picker.notice = e.to_string(),
                        _ => {
                            picker.notice = "Deletion not confirmed. Check the session list.".into()
                        }
                    }
                }
            }
        }
    }
}

pub(super) async fn choose(
    profile: &Profile,
    terminal: &mut Terminal,
    current: Option<&str>,
) -> Result<Selection> {
    Browser::open(profile)
        .await?
        .choose(profile, terminal, current)
        .await
}
fn browser_error(reply: Reply) -> anyhow::Error {
    match reply {
        Reply::Error { message } => anyhow::anyhow!(message),
        _ => anyhow::anyhow!("unexpected session list response"),
    }
}
