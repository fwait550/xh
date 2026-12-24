//! The session owns one roster. Idle agents retain text on disk, not a worker.
use super::{
    Store,
    approval::Approvals,
    feed::{Feed, Run, View, summarize_task},
    work::{self, Admission, Settings},
};
use crate::protocol::{AgentInfo, AgentOp, ReportPolicy, validate_id};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::{Mutex, oneshot, watch};

pub(crate) const MAX_OPEN: usize = 256;
const MAX_WAITING: usize = 64;

#[derive(Default)]
struct Current {
    id: Option<String>,
    state: Option<String>,
}

struct Member {
    settings: Option<Settings>,
    current: Arc<std::sync::Mutex<Current>>,
    feed: Feed,
    key: String,
    profile: String,
    stop: watch::Sender<()>,
    tail: Option<oneshot::Receiver<()>>,
}
impl Member {
    fn new(
        key: String,
        profile: String,
        notify: watch::Sender<bool>,
        restored_task: Option<String>,
    ) -> Self {
        Self {
            settings: None,
            current: Default::default(),
            key,
            profile,
            stop: watch::channel(()).0,
            feed: Feed::new(notify, restored_task),
            tail: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Roster {
    pub approvals: Approvals,
    parent: String,
    session: String,
    store: Store,
    members: Arc<Mutex<BTreeMap<String, Member>>>,
    // The watch value reports a blocked parent. Worker progress wakes the
    // same viewers without changing the parent's state.
    updates: watch::Sender<bool>,
}

/// The completion sender is dropped on every exit, including cancellation.
/// Jobs for other names never wait on this chain.
pub(crate) struct Ticket {
    pub work_id: String,
    pub report_id: String,
    pub duplicate: bool,
    current: Arc<std::sync::Mutex<Current>>,
    feed: Feed,
    pub profile: String,
    pub stop: watch::Receiver<()>,
    pub previous: Option<oneshot::Receiver<()>>,
    _done: oneshot::Sender<()>,
    store: Store,
    key: String,
    session: String,
    _notify: NotifyOnDrop,
}

// This field drops after the stop receiver, so observers sample the new count.
struct NotifyOnDrop(watch::Sender<bool>);
impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.send_modify(|_| {});
    }
}

// Only the parent turn enters a wait, never the tasks in its JoinSet.
// Dropping the future on cancellation releases the indicator too.
#[must_use]
pub(crate) struct AgentWait(watch::Sender<bool>);

impl Drop for AgentWait {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

impl Roster {
    pub fn for_turn(mut self, id: &str) -> Self {
        self.parent = id.to_owned();
        self
    }
    pub async fn recovery(&self, direct: Option<&str>) -> Result<work::Recovery> {
        self.store
            .recovery(
                self.session.clone(),
                self.parent.clone(),
                direct.map(str::to_owned),
            )
            .await
    }
    pub async fn saved(&self, name: &str) -> Option<(String, Option<Settings>)> {
        self.members
            .lock()
            .await
            .get(name)
            .map(|m| (m.profile.clone(), m.settings.clone()))
    }
    pub async fn guide_live(&self, name: &str, id: String, prompt: String) {
        let feed = {
            let members = self.members.lock().await;
            members.get(name).map(|member| member.feed.clone())
        };
        if let Some(feed) = feed {
            feed.guide(id, prompt);
        }
    }
    pub async fn refresh_after_interrupt(&self, parent: &str) -> Result<()> {
        let (session, parent) = (self.session.clone(), parent.to_owned());
        let changes = self
            .store
            .read(move |db| {
                let mut statement = db.prepare(
                    "SELECT a.name, w.work_id, w.state FROM agents a JOIN agent_work w USING(agent_id)
                     WHERE a.session=? AND w.parent_turn=? AND w.state IN ('cancelled','interrupted')",
                )?;
                let rows = statement.query_map(params![session, parent], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<(String, String, String)>>>()?)
            })
            .await?;
        let members = self.members.lock().await;
        for (name, id, state) in changes {
            if let Some(m) = members.get(&name) {
                let mut current = m.current.lock().unwrap();
                if current.id.as_ref() == Some(&id) {
                    current.state = Some(state);
                }
            }
        }
        self.updates.send_modify(|_| {});
        Ok(())
    }

    pub fn wait_for_agent(&self) -> AgentWait {
        self.updates.send_replace(true);
        AgentWait(self.updates.clone())
    }

    pub fn parent_waiting(&self) -> bool {
        *self.updates.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.updates.subscribe()
    }
    pub async fn load(store: &Store, session: &str) -> Result<Self> {
        let id = session.to_owned();
        let updates = watch::channel(false).0;
        let notify = updates.clone();
        let members = store
            .read(move |db| {
                let mut query = db.prepare(
                    "SELECT a.name, a.agent_id, a.profile,
                            coalesce(substr(w.task,1,160), substr(json_extract(a.history,'$[#-1][0]'),1,160), ''),
                            s.settings, w.work_id, w.state
                     FROM agents a LEFT JOIN agent_settings s USING(agent_id)
                     LEFT JOIN agent_work w ON w.rowid=(SELECT max(rowid) FROM agent_work WHERE agent_id=a.agent_id)
                     WHERE a.session=?",
                )?;
                let mut rows = query.query([id])?;
                let mut members = BTreeMap::new();
                while let Some(row) = rows.next()? {
                    let task: String = row.get(3)?;
                    let mut member = Member::new(row.get(1)?, row.get(2)?, notify.clone(), summarize_task(&task));
                    let settings: Option<String> = row.get(4)?;
                    member.settings = settings.as_deref().map(serde_json::from_str).transpose()?;
                    *member.current.lock().unwrap() = Current { id: row.get(5)?, state: row.get(6)? };
                    members.insert(row.get(0)?, member);
                }
                Ok(members)
            })
            .await?;
        Ok(Self {
            approvals: Approvals::new(updates.clone()),
            parent: String::new(),
            session: session.into(),
            store: store.clone(),
            members: Arc::new(Mutex::new(members)),
            updates,
        })
    }
    pub async fn admit(&self, name: &str, profile: &str, request: Admission) -> Result<Ticket> {
        validate_id(name)?;
        validate_id(&request.message_id)?;
        let mut members = self.members.lock().await;
        if let Some(member) = members.get(name) {
            ensure!(
                member.profile == profile,
                "profile is fixed until the agent is closed"
            );
            ensure!(
                member.stop.receiver_count() <= MAX_WAITING,
                "queue_full: {name} has {MAX_WAITING} messages waiting"
            );
        } else {
            ensure!(
                members.len() < MAX_OPEN,
                "session has {MAX_OPEN} open agents, close one or reuse a name"
            );
        }
        let (session, user, role) = (self.session.clone(), name.to_owned(), profile.to_owned());
        let parent = self.parent.clone();
        let (key, settings, receipt) = self
            .store
            .run(move |db| {
                let tx = db.transaction()?;
                // spawn_blocking may finish after the caller is cancelled. Do
                // not create an orphan task after its parent has already ended.
                if !parent.is_empty() {
                    let running: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM turns WHERE session=? AND id=? AND status='running')",
                        params![session, parent], |row| row.get(0),
                    )?;
                    ensure!(running, "parent turn ended");
                }
                // An interrupted caller may have lost an acknowledgement. The
                // identity, immutable settings and queued task commit together.
                tx.execute(
                    "INSERT OR IGNORE INTO agents(session,name,agent_id,profile) VALUES (?,?,?,?)",
                    params![session, user, crate::new_id(), role],
                )?;
                let (key, saved): (String, String) = tx.query_row(
                    "SELECT agent_id,profile FROM agents WHERE session=? AND name=?",
                    params![session, user],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                ensure!(role == saved, "profile is fixed until the agent is closed");
                tx.execute(
                    "INSERT OR IGNORE INTO agent_settings(agent_id,settings) VALUES (?,?)",
                    params![key, serde_json::to_string(&request.settings)?],
                )?;
                let stored: String = tx.query_row(
                    "SELECT settings FROM agent_settings WHERE agent_id=?",
                    [&key],
                    |r| r.get(0),
                )?;
                ensure!(
                    serde_json::from_str::<Settings>(&stored)? == request.settings,
                    "agent settings changed, retry with the saved settings"
                );
                let receipt = work::admit(&tx, &key, &parent, &request)?;
                tx.commit()?;
                Ok((key, request.settings, receipt))
            })
            .await?;
        let work::Receipt {
            work_id,
            report_id,
            duplicate,
        } = receipt;
        let member = members
            .entry(name.into())
            .or_insert_with(|| Member::new(key, profile.into(), self.updates.clone(), None));
        member.settings = Some(settings);
        if !duplicate && member.stop.receiver_count() == 0 {
            *member.current.lock().unwrap() = Current {
                id: Some(work_id.clone()),
                state: Some("queued".into()),
            };
        }
        let (done, tail) = oneshot::channel();
        let ticket = Ticket {
            session: self.session.clone(),
            work_id,
            report_id,
            duplicate,
            current: member.current.clone(),
            feed: member.feed.clone(),
            _notify: NotifyOnDrop(self.updates.clone()),
            profile: member.profile.clone(),
            stop: member.stop.subscribe(),
            previous: if duplicate {
                None
            } else {
                member.tail.replace(tail)
            },
            _done: done,
            key: member.key.clone(),
            store: self.store.clone(),
        };
        self.updates.send_modify(|_| {});
        Ok(ticket)
    }
    #[cfg(test)]
    async fn reserve(&self, name: &str, profile: Option<&str>, fallback: &str) -> Result<Ticket> {
        self.admit(
            name,
            profile.unwrap_or(fallback),
            Admission {
                task: "test".into(),
                message_id: crate::new_id(),
                resume: false,
                settings: Settings {
                    route: crate::protocol::Route {
                        provider: "lab".into(),
                        selected_from: None,
                        endpoint: "https://example.org".into(),
                        model: "test".into(),
                    },
                    context_window: None,
                    choice: crate::protocol::Choice {
                        model: "test".into(),
                        effort: None,
                    },
                    instructions: None,
                    access: Default::default(),
                    report: Default::default(),
                    approval: Default::default(),
                },
            },
        )
        .await
    }
    pub async fn observe(
        &self,
        name: &str,
    ) -> Result<(watch::Receiver<Option<View>>, Option<View>)> {
        let (key, rx) = {
            let members = self.members.lock().await;
            let member = members.get(name).context("agent is not open")?;
            (member.key.clone(), member.feed.subscribe())
        };
        let saved = if rx.borrow().is_none() {
            let mut view = View::history(&key, &history(&self.store, key.clone()).await?.0);
            self.store
                .restore_agent_previews(&self.session, &key, &mut view)
                .await;
            Some(view)
        } else {
            None
        };
        Ok((rx, saved))
    }
    pub async fn close_many(&self, names: &[String]) -> Result<()> {
        ensure!(
            !names.is_empty() && names.len() <= MAX_OPEN,
            "expected one or more agents"
        );
        let mut members = self.members.lock().await;
        let mut ids = std::collections::BTreeSet::new();
        for name in names {
            let member = members.get(name).context("agent is not open")?;
            ensure!(ids.insert(member.key.clone()), "duplicate agent name");
        }
        let session = self.session.clone();
        self.store
            .run(move |db| {
                super::previews::ensure_schema(db)?;
                let tx = db.transaction()?;
                for id in ids {
                    ensure!(
                        tx.execute("DELETE FROM agents WHERE agent_id=?", [&id])? == 1,
                        "agent closed"
                    );
                    super::previews::delete_agent(&tx, &session, &id)?;
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        for name in names {
            members.remove(name);
            self.approvals.cancel(name);
        }
        self.updates.send_modify(|_| {});
        Ok(())
    }

    pub async fn control(&self, op: &AgentOp) -> Result<Vec<AgentInfo>> {
        if let AgentOp::Close(name) = op {
            self.close_many(std::slice::from_ref(name)).await?;
        }
        let mut members = self.members.lock().await;
        match op {
            AgentOp::Status => (),
            AgentOp::Approve { name, id } | AgentOp::Deny { name, id } => {
                self.approvals
                    .decide(name, id, matches!(op, AgentOp::Approve { .. }), true)?;
            }
            AgentOp::Stop(name) => {
                let member = members.get_mut(name).context("agent is not open")?;
                let key = member.key.clone();
                member.stop = watch::channel(()).0;
                self.approvals.cancel(name);
                member.tail = None;
                self.store.run(move |db| {
                    db.execute("UPDATE agent_work SET state='cancelled',report=NULL WHERE agent_id=? AND state IN ('queued','running','waiting_for_approval','waiting_for_reply')", [key])?;
                    Ok(())
                }).await?;
                let mut current = member.current.lock().unwrap();
                if matches!(current.state.as_deref(), Some("queued" | "running")) {
                    current.state = Some("cancelled".into());
                }
            }
            AgentOp::Close(_) => (),
        }
        if !matches!(op, AgentOp::Status) {
            self.updates.send_modify(|_| {});
        }
        Ok(members
            .iter()
            .map(|(name, m)| {
                let count = m.stop.receiver_count();
                let current = m.current.lock().unwrap();
                let progress = m.feed.progress();
                let state = match progress.as_ref().map(|p| p.phase) {
                    Some(crate::protocol::AgentPhase::WaitingForApproval) => {
                        Some("waiting_for_approval".into())
                    }
                    Some(crate::protocol::AgentPhase::WaitingForReply) => {
                        Some("waiting_for_reply".into())
                    }
                    _ => current.state.clone(),
                };
                AgentInfo {
                    provider: m.settings.as_ref().map(|s| s.route.provider.clone()),
                    context_window: m.settings.as_ref().and_then(|s| s.context_window),
                    model: m.settings.as_ref().map(|s| s.choice.model.clone()),
                    effort: m.settings.as_ref().and_then(|s| s.choice.effort.clone()),
                    report: m
                        .settings
                        .as_ref()
                        .map_or(ReportPolicy::Final, |s| s.report),
                    work_id: current.id.clone(),
                    state,
                    approval: self.approvals.get(name),
                    name: name.clone(),
                    profile: m.profile.clone(),
                    running: count > 0,
                    queued: count.saturating_sub(1),
                    task: m.feed.task(),
                    started_at_ms: m.feed.started_at_ms(),
                    progress,
                }
            })
            .collect())
    }
}

type WorkerHistory = (Vec<(String, String)>, Option<String>);

async fn history(store: &Store, key: String) -> Result<WorkerHistory> {
    store
        .read(move |db| {
            let (json, notes): (String, Option<String>) = db.query_row(
                "SELECT history,handoff FROM agents WHERE agent_id=?",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((serde_json::from_str(&json)?, notes))
        })
        .await
}
impl Ticket {
    pub async fn history(&self) -> Result<WorkerHistory> {
        history(&self.store, self.key.clone()).await
    }
    pub async fn start(&self, previous: &[(String, String)], task: &str) -> Run {
        let mut view = View::history(&self.key, previous);
        if !previous.is_empty() {
            self.store
                .restore_agent_previews(&self.session, &self.key, &mut view)
                .await;
        }
        let id = format!("{}-{}", self.key, previous.len());
        self.feed.start_view_with_id(view, id, task)
    }
    pub async fn save_previews(&self, result: &str) {
        let mut turn = {
            let rx = self.feed.subscribe();
            let state = rx.borrow();
            let Some(view) = state.as_ref() else { return };
            let Some(turn) = view.snapshot.turns.last() else {
                return;
            };
            turn.clone()
        };
        // Streaming can include intermediate messages absent from the final reply.
        turn.output = result.to_owned();
        let rx = self.feed.subscribe();
        let details_snapshot = {
            let state = rx.borrow();
            let Some(view) = state.as_ref() else { return };
            let mut full = crate::detail::Details::default();
            for row in view.details.rows_for_save(&turn.id) {
                full.record_saved_for_agent(row);
            }
            full
        };
        self.store
            .save_agent_previews(&self.session, &self.key, &turn, &details_snapshot)
            .await;
    }
    pub fn work(&self) -> work::Work {
        work::Work::new(self.store.clone(), self.work_id.clone())
    }

    pub async fn begin(&self) -> Result<()> {
        self.work().transition("queued", "running").await?;
        *self.current.lock().unwrap() = Current {
            id: Some(self.work_id.clone()),
            state: Some("running".into()),
        };
        Ok(())
    }

    /// A stop or close must never commit into a new incarnation of a worker.
    pub async fn finish(
        &self,
        history: Option<WorkerHistory>,
        report: Option<String>,
        defer: bool,
    ) -> Result<()> {
        let key = self.key.clone();
        let stop = self.stop.clone();
        let id = self.work_id.clone();
        let state = if history.is_some() {
            "completed"
        } else {
            "failed"
        };
        self.store
            .run(move |db| {
                let tx = db.transaction()?;
                ensure!(stop.has_changed().is_ok(), "agent stopped");
                let changed = tx.execute(
                    "UPDATE agent_work SET state=?2,report=?3,
                 delivery=CASE WHEN ?4 OR ?3 IS NULL THEN NULL ELSE parent_turn END
                 WHERE work_id=?1 AND state='running'",
                    params![id, state, report, defer],
                )?;
                ensure!(changed == 1, "agent stopped");
                if let Some((history, notes)) = history {
                    let changed = tx.execute(
                        "UPDATE agents SET history=?1,handoff=?3 WHERE agent_id=?2",
                        params![serde_json::to_string(&history)?, key, notes],
                    )?;
                    ensure!(changed == 1, "agent closed");
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        let mut current = self.current.lock().unwrap();
        if current.id.as_deref() == Some(&self.work_id) {
            current.state = Some(state.into());
        }
        Ok(())
    }

    #[cfg(test)]
    pub async fn save(self, history: Vec<(String, String)>) -> Result<()> {
        self.begin().await?;
        self.finish(Some((history, None)), None, false).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parent_wait_survives_worker_notifications_and_clears_on_cancel() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::open(dir.path().join("state")).await?;
        db.create("s", "example", None, None, None).await?;
        let roster = Roster::load(&db, "s").await?;
        let mut changes = roster.subscribe();
        let active = roster.clone();
        let parent = tokio::spawn(async move {
            let _waiting = active.wait_for_agent();
            std::future::pending::<()>().await;
        });
        changes.changed().await?;
        assert!(roster.parent_waiting());
        let ticket = roster.reserve("reader", None, "default").await?;
        let run = ticket.start(&[], "task").await;
        assert!(*changes.borrow_and_update());
        drop(run);
        drop(ticket);
        assert!(*changes.borrow_and_update());
        assert!(*roster.subscribe().borrow());
        parent.abort();
        assert!(parent.await.unwrap_err().is_cancelled());
        assert!(changes.has_changed()?);
        assert!(!roster.parent_waiting());
        Ok(())
    }

    #[tokio::test]
    async fn worker_history_survives_the_old_byte_limit_and_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state");
        let expected: Vec<_> = (0..8)
            .map(|n| (format!("task {n}"), "x".repeat(24 * 1024)))
            .collect();
        {
            let db = Store::open(path.clone()).await?;
            db.create("s", "example", None, None, None).await?;
            let roster = Roster::load(&db, "s").await?;
            roster
                .reserve("worker", None, "default")
                .await?
                .save(expected.clone())
                .await?;
        }
        let db = Store::open(path).await?;
        let roster = Roster::load(&db, "s").await?;
        let saved = roster
            .reserve("worker", None, "default")
            .await?
            .history()
            .await?
            .0;
        assert_eq!(saved.len(), expected.len());
        assert!(saved == expected);
        Ok(())
    }
    #[tokio::test]
    async fn limits_count_open_names_and_current_backlog_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::open(dir.path().join("state")).await?;
        db.create("a", "first", None, None, None).await?;
        db.create("b", "other", None, None, None).await?;
        let roster = Roster::load(&db, "a").await?;
        for i in 0..MAX_OPEN {
            roster
                .reserve(&format!("worker{i}"), None, "default")
                .await?;
        }
        assert!(roster.reserve("extra", None, "default").await.is_err());
        Roster::load(&db, "b")
            .await?
            .reserve("extra", None, "default")
            .await?;
        let mut tickets = vec![];
        for _ in 0..=MAX_WAITING {
            tickets.push(roster.reserve("worker0", None, "default").await?);
        }
        assert!(roster.reserve("worker0", None, "default").await.is_err());
        assert_eq!(roster.control(&AgentOp::Status).await?[0].queued, 64);
        roster.control(&AgentOp::Stop("worker0".into())).await?;
        assert!(tickets.iter().all(|t| t.stop.has_changed().is_err()));
        let old = roster.reserve("worker0", None, "default").await?;
        roster.control(&AgentOp::Close("worker0".into())).await?;
        let fresh = roster.reserve("worker0", None, "default").await?;
        assert!(
            old.save(vec![("question".into(), "late".into())])
                .await
                .is_err()
        );
        assert!(fresh.history().await?.0.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn worker_previews_use_stable_turn_ids_and_clean_up_on_close() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sessions.sqlite3");
        let agent_key = {
            let db = Store::open(path.clone()).await?;
            db.create("s", "example", None, None, None).await?;
            let roster = Roster::load(&db, "s").await?;
            let ticket = roster.reserve("reader", None, "default").await?;
            let key = ticket.key.clone();
            let run = ticket.start(&[], "inspect").await;
            run.detail(crate::detail::Kind::Thinking, "worker-thought", None);
            let mut step = crate::protocol::ToolStep {
                agent: None,
                at: crate::protocol::Anchor::default(),
                index: 0,
                name: "read".into(),
                status: crate::protocol::ToolStatus::Running,
            };
            run.tool(&step);
            run.detail(
                crate::detail::Kind::Call(0),
                r#"{"path":"notes.txt"}"#,
                None,
            );
            run.detail(crate::detail::Kind::Result(0), "secret-note-body", None);
            step.status = crate::protocol::ToolStatus::Done;
            run.tool(&step);
            run.text("worker-done");
            run.finish(crate::protocol::Status::Completed);
            ticket.save_previews("worker-done").await;
            ticket
                .save(vec![("inspect".into(), "worker-done".into())])
                .await?;
            key
        };

        let db = Store::open(path).await?;
        let expected_turn = format!("{agent_key}-0");
        let details = db
            .history_details(
                "s",
                Some(&agent_key),
                std::slice::from_ref(&expected_turn),
                None,
            )
            .await?;
        assert_eq!(details.len(), 3);
        assert!(details.iter().any(|row| row.text == "secret-note-body"));

        let roster = Roster::load(&db, "s").await?;
        let (_rx, saved) = roster.observe("reader").await?;
        let saved = saved.expect("restored worker view");
        assert_eq!(saved.snapshot.turns.len(), 1);
        assert_eq!(saved.snapshot.turns[0].id, expected_turn);
        assert_eq!(saved.snapshot.turns[0].tools.len(), 1);
        assert_eq!(saved.details.rows.len(), 3);

        roster.control(&AgentOp::Close("reader".into())).await?;
        let cleared = db
            .history_details("s", Some(&agent_key), &[expected_turn], None)
            .await?;
        assert!(cleared.is_empty());
        Ok(())
    }
}
