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

#[derive(Clone, Default)]
struct Current {
    id: Option<String>,
    state: Option<String>,
    elapsed_ms: Option<u64>,
}

struct Member {
    archived_name: Option<String>,
    settings: Option<Settings>,
    current: Arc<std::sync::Mutex<Current>>,
    feed: Feed,
    key: String,
    profile: String,
    stop: watch::Sender<()>,
    tail: Option<oneshot::Receiver<()>>,
}
impl Member {
    fn stop(&mut self, now: Option<u64>) {
        self.stop = watch::channel(()).0;
        self.tail = None;
        let mut current = self.current.lock().unwrap();
        if matches!(
            current.state.as_deref(),
            Some("queued" | "running" | "waiting_for_approval" | "waiting_for_reply")
        ) {
            if current.state.as_deref() != Some("queued") {
                current.elapsed_ms = self
                    .feed
                    .started_at_ms()
                    .zip(now)
                    .map(|(start, end)| end.saturating_sub(start));
            }
            current.state = Some("cancelled".into());
        }
    }

    fn new(
        key: String,
        profile: String,
        notify: watch::Sender<bool>,
        restored_task: Option<String>,
    ) -> Self {
        Self {
            archived_name: None,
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
            .filter(|m| m.archived_name.is_none())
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
                    "SELECT a.name, w.work_id, w.state, w.elapsed_ms FROM agents a JOIN agent_work w USING(agent_id)
                     WHERE a.session=? AND w.parent_turn=? AND w.state IN ('cancelled','interrupted')",
                )?;
                let rows = statement.query_map(params![session, parent], |r| {
                    Ok((r.get::<_, String>(0)?, Current { id: r.get(1)?, state: r.get(2)?, elapsed_ms: r.get(3)? }))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        let members = self.members.lock().await;
        for (name, update) in changes {
            if let Some(m) = members.get(&name) {
                let mut current = m.current.lock().unwrap();
                if current.id == update.id {
                    *current = update;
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
                            coalesce(substr(w.task,1,160), (SELECT substr(prompt,1,160) FROM agent_turns WHERE agent_id=a.agent_id ORDER BY ordinal DESC LIMIT 1), ''),
                            s.settings, w.work_id, w.state, w.elapsed_ms, a.archived_name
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
                    *member.current.lock().unwrap() = Current { id: row.get(5)?, state: row.get(6)?, elapsed_ms: row.get(7)? };
                    member.archived_name = row.get(8)?;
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
        ensure!(
            !name
                .strip_prefix("archive-")
                .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())),
            "archived agent is read-only"
        );
        let mut members = self.members.lock().await;
        if let Some(member) = members.get(name) {
            ensure!(
                member.archived_name.is_none(),
                "archived agent is read-only"
            );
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
                members
                    .values()
                    .filter(|m| m.archived_name.is_none())
                    .count()
                    < MAX_OPEN,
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
                    "SELECT agent_id,profile FROM agents WHERE session=? AND name=? AND archived_name IS NULL",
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
                elapsed_ms: None,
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
                        provider: None,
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
            Some(restored_view(&self.store, &self.session, &key).await?.0)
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
            ensure!(
                member.archived_name.is_none(),
                "archived agent is read-only"
            );
            ensure!(ids.insert(member.key.clone()), "duplicate agent name");
        }
        let now = super::feed::now_ms();
        self.store
            .run(move |db| {
                let tx = db.transaction()?;
                for id in ids {
                    work::cancel(&tx, &id, now)?;
                    ensure!(
                        tx.execute("UPDATE agents SET archived_name=name, name='archive-' || agent_id, handoff=NULL WHERE agent_id=? AND archived_name IS NULL", [&id])? == 1,
                        "agent closed"
                    );
                    tx.execute("UPDATE agent_work SET report=NULL, delivery=NULL WHERE agent_id=?", [&id])?;
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        for name in names {
            let mut member = members.remove(name).expect("validated under roster lock");
            member.stop(now);
            // Drop live subscriptions and load committed history on the next observation.
            member.feed = Feed::new(self.updates.clone(), member.feed.task());
            let current = member.current.lock().unwrap().clone();
            member.current = Arc::new(std::sync::Mutex::new(current));
            member.archived_name = Some(name.clone());
            members.insert(format!("archive-{}", member.key), member);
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
                ensure!(
                    member.archived_name.is_none(),
                    "archived agent is read-only"
                );
                let key = member.key.clone();
                let now = super::feed::now_ms();
                self.store
                    .run(move |db| work::cancel(db, &key, now))
                    .await?;
                member.stop(now);
                self.approvals.cancel(name);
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
                let state = match progress.as_ref().filter(|_| count > 0).map(|p| p.phase) {
                    Some(crate::protocol::AgentPhase::WaitingForApproval) => {
                        Some("waiting_for_approval".into())
                    }
                    Some(crate::protocol::AgentPhase::WaitingForReply) => {
                        Some("waiting_for_reply".into())
                    }
                    _ => current.state.clone(),
                };
                AgentInfo {
                    agent_id: Some(m.key.clone()),
                    archived_name: m.archived_name.clone(),
                    elapsed_ms: current.elapsed_ms,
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
            let notes: Option<String> = db.query_row(
                "SELECT handoff FROM agents WHERE agent_id=?1",
                [&key],
                |r| r.get(0),
            )?;
            let mut stmt = db.prepare_cached(
                "SELECT prompt, output, guidance
                 FROM agent_turns
                 WHERE agent_id=?1
                 ORDER BY ordinal",
            )?;
            let rows = stmt
                .query_map([&key], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut turns = Vec::with_capacity(rows.len());
            for (mut prompt, output, guidance_json) in rows {
                if let Ok(guidance) =
                    serde_json::from_str::<Vec<crate::protocol::Guidance>>(&guidance_json)
                {
                    for item in guidance {
                        prompt.push_str("\n\n");
                        prompt.push_str(&item.prompt);
                    }
                }
                turns.push((prompt, output));
            }
            Ok((turns, notes))
        })
        .await
}

async fn restored_view(store: &Store, session: &str, key: &str) -> Result<(View, usize)> {
    let key_owned = key.to_owned();
    let (turns, total) = store
        .read(move |db| {
            let total: usize = db.query_row(
                "SELECT count(*) FROM agent_turns WHERE agent_id=?1",
                [&key_owned],
                |r| r.get(0),
            )?;
            let mut stmt = db.prepare_cached(
                "SELECT turn_id, prompt, output, guidance
                 FROM agent_turns
                 WHERE agent_id=?1
                 ORDER BY ordinal DESC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(
                    params![&key_owned, (crate::protocol::MAX_TURNS - 1) as i64],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let turns: Vec<crate::protocol::Turn> = rows
                .into_iter()
                .rev()
                .map(
                    |(id, prompt, output, guidance_json)| crate::protocol::Turn {
                        id,
                        agent: None,
                        prompt,
                        output,
                        status: crate::protocol::Status::Completed,
                        steering: false,
                        guidance: serde_json::from_str(&guidance_json).unwrap_or_default(),
                        context_tokens: None,
                        boundary: None,
                        choice: None,
                        max_requests: None,
                        stats: None,
                        tools: vec![],
                        error: None,
                    },
                )
                .collect();
            Ok((turns, total))
        })
        .await?;
    let mut view = View::from_turns(key, turns);
    if !view.snapshot.turns.is_empty() {
        store.restore_agent_previews(session, key, &mut view).await;
    }
    Ok((view, total))
}

impl Ticket {
    pub async fn history(&self) -> Result<WorkerHistory> {
        history(&self.store, self.key.clone()).await
    }
    pub async fn start(&self, task: &str) -> Result<Run> {
        let (view, next_ordinal) = restored_view(&self.store, &self.session, &self.key).await?;
        let id = format!("{}-{}", self.key, next_ordinal);
        Ok(self.feed.start_view_with_id(view, id, task))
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
            elapsed_ms: None,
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
        let elapsed_ms = self
            .feed
            .started_at_ms()
            .zip(super::feed::now_ms())
            .map(|(start, end)| end.saturating_sub(start));
        let live_guidance: Option<(String, Vec<crate::protocol::Guidance>)> = {
            let rx = self.feed.subscribe();
            let state = rx.borrow();
            state
                .as_ref()
                .and_then(|view| view.snapshot.turns.last())
                .map(|turn| (turn.id.clone(), turn.guidance.clone()))
        };
        self.store
            .run(move |db| {
                let tx = db.transaction()?;
                ensure!(stop.has_changed().is_ok(), "agent stopped");
                let changed = tx.execute(
                    "UPDATE agent_work SET state=?2,report=?3,elapsed_ms=?5,
                 delivery=CASE WHEN ?4 OR ?3 IS NULL THEN NULL ELSE parent_turn END
                 WHERE work_id=?1 AND state='running'",
                    params![id, state, report, defer, elapsed_ms],
                )?;
                ensure!(changed == 1, "agent stopped");
                if let Some((history, notes)) = history {
                    let changed = tx.execute(
                        "UPDATE agents SET handoff=?2 WHERE agent_id=?1",
                        params![key, notes],
                    )?;
                    ensure!(changed == 1, "agent closed");
                    let existing: usize = tx.query_row(
                        "SELECT count(*) FROM agent_turns WHERE agent_id=?1",
                        [&key],
                        |r| r.get(0),
                    )?;
                    for (ordinal, (prompt, output)) in
                        history.into_iter().enumerate().skip(existing)
                    {
                        let turn_id = format!("{key}-{ordinal}");
                        let guidance = match &live_guidance {
                            Some((live_id, items)) if live_id == &turn_id => {
                                serde_json::to_string(items)?
                            }
                            _ => "[]".to_owned(),
                        };
                        tx.execute(
                            "INSERT INTO agent_turns
                                (agent_id, ordinal, turn_id, prompt, output, guidance)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                            params![key, ordinal as i64, turn_id, prompt, output, guidance],
                        )?;
                    }
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        let mut current = self.current.lock().unwrap();
        if current.id.as_deref() == Some(&self.work_id) {
            current.state = Some(state.into());
            current.elapsed_ms = elapsed_ms;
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
        let run = ticket.start("task").await?;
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
    async fn archived_workers_keep_previews_and_are_read_only_after_name_reuse() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sessions.sqlite3");
        let agent_key = {
            let db = Store::open(path.clone()).await?;
            db.create("s", "example", None, None, None).await?;
            let roster = Roster::load(&db, "s").await?;
            let ticket = roster.reserve("reader", None, "default").await?;
            let key = ticket.key.clone();
            let run = ticket.start("inspect").await?;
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

        let closed = roster.control(&AgentOp::Close("reader".into())).await?;
        assert_eq!(closed.len(), 1);
        let archive = &closed[0].name;
        assert_eq!(closed[0].archived_name.as_deref(), Some("reader"));
        assert!(roster.reserve(archive, None, "default").await.is_err());
        assert!(
            roster
                .control(&AgentOp::Stop(archive.clone()))
                .await
                .is_err()
        );
        assert!(
            roster
                .control(&AgentOp::Close(archive.clone()))
                .await
                .is_err()
        );
        let next = roster.reserve("reader", None, "default").await?;
        assert_ne!(next.key, agent_key);
        assert!(next.history().await?.0.is_empty());
        let restored = Roster::load(&db, "s").await?;
        let (_, saved) = restored.observe(archive).await?;
        let view = saved.expect("archived view");
        assert_eq!(view.snapshot.turns[0].id, expected_turn);
        assert_eq!(view.details.rows.len(), 3);
        assert_eq!(
            db.agent_history("s", archive, None).await?[0].output,
            "worker-done"
        );
        Ok(())
    }

    #[tokio::test]
    async fn guidance_survives_reopen_with_matching_preview_fingerprint_and_paginates_past_64()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sessions.sqlite3");
        let total_turns = crate::protocol::MAX_TURNS + 6;
        let agent_key = {
            let db = Store::open(path.clone()).await?;
            db.create("s", "example", None, None, None).await?;
            let roster = Roster::load(&db, "s").await?;

            // Turn 0 with live guidance and tool previews.
            let ticket = roster.reserve("worker", None, "default").await?;
            let key = ticket.key.clone();
            ticket.begin().await?;
            let run = ticket.start("initial task").await?;
            let mut step = crate::protocol::ToolStep {
                agent: None,
                at: crate::protocol::Anchor::default(),
                index: 0,
                name: "read".into(),
                status: crate::protocol::ToolStatus::Running,
            };
            run.tool(&step);
            run.detail(crate::detail::Kind::Call(0), r#"{"path":"a.rs"}"#, None);
            run.detail(crate::detail::Kind::Result(0), "file-body", None);
            step.status = crate::protocol::ToolStatus::Done;
            run.tool(&step);
            run.text("partial ");
            roster
                .guide_live("worker", "g1".into(), "focus on tests".into())
                .await;
            run.text("final answer");
            ticket
                .finish(
                    Some((
                        vec![("initial task".into(), "partial final answer".into())],
                        Some("saved-note".into()),
                    )),
                    None,
                    false,
                )
                .await?;
            run.finish(crate::protocol::Status::Completed);
            ticket.save_previews("partial final answer").await;

            // Append additional turns incrementally past MAX_TURNS (64).
            for n in 1..total_turns {
                let ticket = roster.reserve("worker", None, "default").await?;
                ticket.begin().await?;
                let (mut hist, _) = ticket.history().await?;
                assert_eq!(hist.len(), n);
                if n == 1 {
                    // LLM history folds guidance onto the initial prompt.
                    assert_eq!(hist[0].0, "initial task\n\nfocus on tests");
                }
                let prompt = format!("task-{n}");
                let output = format!("reply-{n}");
                let run = ticket.start(&prompt).await?;
                run.text(&output);
                hist.push((prompt, output.clone()));
                ticket.finish(Some((hist, None)), None, false).await?;
                run.finish(crate::protocol::Status::Completed);
                ticket.save_previews(&output).await;
            }
            key
        };

        // Reopen store and verify guidance, preview tools, and >64 pagination.
        let db = Store::open(path).await?;
        let roster = Roster::load(&db, "s").await?;

        // Observe restores the latest MAX_TURNS - 1 turns.
        let (_rx, saved) = roster.observe("worker").await?;
        let saved = saved.expect("restored view");
        assert_eq!(saved.snapshot.turns.len(), crate::protocol::MAX_TURNS - 1);
        assert_eq!(
            saved.snapshot.turns.last().unwrap().id,
            format!("{agent_key}-{}", total_turns - 1)
        );

        // Next start uses total_turns as ordinal (unique past 64 turns).
        let next_ticket = roster.reserve("worker", None, "default").await?;
        let next_run = next_ticket.start("after-reopen").await?;
        {
            let rx = roster.observe("worker").await?.0;
            let live = rx.borrow();
            let last = live.as_ref().unwrap().snapshot.turns.last().unwrap();
            assert_eq!(last.id, format!("{agent_key}-{total_turns}"));
        }
        drop(next_run);
        drop(next_ticket);

        // Paginate backwards through Store::agent_history all the way to turn 0.
        let page1 = db.agent_history("s", "worker", None).await?;
        assert_eq!(page1.len(), crate::protocol::MAX_TURNS);
        assert_eq!(
            page1.last().unwrap().id,
            format!("{agent_key}-{}", total_turns - 1)
        );
        let page2 = db
            .agent_history("s", &agent_key, Some(&page1[0].id))
            .await?;
        assert_eq!(page2.len(), total_turns - crate::protocol::MAX_TURNS);
        assert_eq!(page2[0].id, format!("{agent_key}-0"));
        assert_eq!(page2[0].prompt, "initial task");
        assert_eq!(page2[0].output, "partial final answer");
        assert_eq!(page2[0].guidance.len(), 1);
        assert_eq!(page2[0].guidance[0].prompt, "focus on tests");
        assert_eq!(
            page2[0].tools.len(),
            1,
            "preview fingerprint must match raw prompt + output even with guidance"
        );
        assert!(
            db.agent_history("s", "worker", Some(&page2[0].id))
                .await?
                .is_empty()
        );

        let closed = roster.control(&AgentOp::Close("worker".into())).await?;
        let archive = &closed[0].name;
        assert_eq!(db.agent_history("s", archive, None).await?, page1);
        assert_eq!(
            db.agent_history("s", archive, Some(&page1[0].id)).await?,
            page2
        );
        Ok(())
    }
}
