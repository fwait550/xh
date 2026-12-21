//! The session owns one roster. Idle agents retain text on disk, not a worker.
use super::{
    Store,
    feed::{Feed, Run, View, summarize_task},
};
use crate::protocol::{AgentInfo, AgentOp, validate_id};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::{Mutex, oneshot, watch};

pub(crate) const MAX_OPEN: usize = 256;
const MAX_WAITING: usize = 64;

struct Member {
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
    feed: Feed,
    pub profile: String,
    pub stop: watch::Receiver<()>,
    pub previous: Option<oneshot::Receiver<()>>,
    _done: oneshot::Sender<()>,
    store: Store,
    key: String,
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
            .run(move |db| {
                let mut query =
                    db.prepare("SELECT name,agent_id,profile,coalesce(substr(json_extract(history,'$[#-1][0]'),1,160),'') FROM agents WHERE session=?")?;
                Ok(query
                    .query_map([id], |r| {
                        let history: String = r.get(3)?;
                        Ok((
                            r.get(0)?,
                            Member::new(
                                r.get(1)?,
                                r.get(2)?,
                                notify.clone(),
                                summarize_task(&history),
                            ),
                        ))
                    })?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await?;
        Ok(Self {
            session: session.into(),
            store: store.clone(),
            members: Arc::new(Mutex::new(members)),
            updates,
        })
    }
    pub async fn reserve(
        &self,
        name: &str,
        profile: Option<&str>,
        fallback: &str,
    ) -> Result<Ticket> {
        validate_id(name)?;
        let mut members = self.members.lock().await;
        if !members.contains_key(name) {
            ensure!(
                members.len() < MAX_OPEN,
                "session has {MAX_OPEN} open agents, close one or reuse a name"
            );
            let profile = profile.unwrap_or(fallback).to_owned();
            let id = crate::new_id();
            let (session, user) = (self.session.clone(), name.to_owned());
            let notify = self.updates.clone();
            let member = self
                .store
                .run(move |db| {
                    // A cancelled caller can lose its acknowledgement after INSERT.
                    // Recover the same durable identity on a subsequent message.
                    if db.execute(
                        "INSERT INTO agents(session,name,agent_id,profile) VALUES (?1,?2,?3,?4) ON CONFLICT(session,name) DO NOTHING",
                        params![session, user, id, profile],
                    )?==0 {
                        let (id, profile, history): (String, String, String) = db.query_row(
                            "SELECT agent_id,profile,coalesce(substr(json_extract(history,'$[#-1][0]'),1,160),'') FROM agents WHERE session=? AND name=?",
                            params![session, user],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )?;
                        return Ok(Member::new(id, profile, notify, summarize_task(&history)));
                    }
                    Ok(Member::new(id, profile, notify, None))
                })
                .await?;
            members.insert(name.into(), member);
        }
        let member = members.get_mut(name).context("agent unavailable")?;
        ensure!(
            profile.is_none_or(|p| p == member.profile),
            "profile is fixed until the agent is closed"
        );
        ensure!(
            member.stop.receiver_count() <= MAX_WAITING,
            "queue_full: {name} has {MAX_WAITING} messages waiting"
        );
        let (done, tail) = oneshot::channel();
        let ticket = Ticket {
            feed: member.feed.clone(),
            _notify: NotifyOnDrop(self.updates.clone()),
            profile: member.profile.clone(),
            stop: member.stop.subscribe(),
            previous: member.tail.replace(tail),
            _done: done,
            key: member.key.clone(),
            store: self.store.clone(),
        };
        self.updates.send_modify(|_| {});
        Ok(ticket)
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
            Some(View::history(
                &key,
                &history(&self.store, key.clone()).await?,
            ))
        } else {
            None
        };
        Ok((rx, saved))
    }
    pub async fn control(&self, op: &AgentOp) -> Result<Vec<AgentInfo>> {
        let mut members = self.members.lock().await;
        match op {
            AgentOp::Status => (),
            AgentOp::Stop(name) => {
                let member = members.get_mut(name).context("agent is not open")?;
                member.stop = watch::channel(()).0;
                member.tail = None;
            }
            AgentOp::Close(name) => {
                let key = members.get(name).context("agent is not open")?.key.clone();
                self.store
                    .run(move |db| {
                        db.execute("DELETE FROM agents WHERE agent_id=?", [key])?;
                        Ok(())
                    })
                    .await?;
                members.remove(name);
            }
        }
        if !matches!(op, AgentOp::Status) {
            self.updates.send_modify(|_| {});
        }
        Ok(members
            .iter()
            .map(|(name, m)| {
                let count = m.stop.receiver_count();
                AgentInfo {
                    name: name.clone(),
                    profile: m.profile.clone(),
                    running: count > 0,
                    queued: count.saturating_sub(1),
                    task: m.feed.task(),
                    started_at_ms: m.feed.started_at_ms(),
                    progress: m.feed.progress(),
                }
            })
            .collect())
    }
}

async fn history(store: &Store, key: String) -> Result<Vec<(String, String)>> {
    store
        .run(move |db| {
            let json: String =
                db.query_row("SELECT history FROM agents WHERE agent_id=?", [key], |r| {
                    r.get(0)
                })?;
            Ok(serde_json::from_str(&json)?)
        })
        .await
}
impl Ticket {
    pub async fn history(&self) -> Result<Vec<(String, String)>> {
        history(&self.store, self.key.clone()).await
    }
    pub fn start(&self, previous: &[(String, String)], task: &str) -> Run {
        self.feed.start(&self.key, previous, task)
    }
    /// Save every completed exchange. Only the viewer paginates these pairs.
    pub async fn save(self, history: Vec<(String, String)>) -> Result<()> {
        let key = self.key.clone();
        let stop = self.stop;
        self.store
            .run(move |db| {
                // Never write a stale worker's reply into a reopened identity.
                ensure!(stop.has_changed().is_ok(), "agent stopped");
                ensure!(
                    db.execute(
                        "UPDATE agents SET history=?1 WHERE agent_id=?2",
                        params![serde_json::to_string(&history)?, key]
                    )? == 1,
                    "agent closed"
                );
                Ok(())
            })
            .await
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
        let run = ticket.start(&[], "task");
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
            .await?;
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
        assert!(fresh.history().await?.is_empty());
        Ok(())
    }
}
