//! Bounded messages between one parent turn and its workers. A child addresses
//! only its parent. Progress stays local; findings, blockers and questions enter
//! the parent inbox, and only a question waits for a named reply.
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{oneshot, watch};

pub(super) const MAX_MESSAGE: usize = 16 * 1024;
pub(super) const MAX_INBOX: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Progress,
    Finding,
    Blocked,
    Question,
}

impl Kind {
    pub fn waits_for_reply(self) -> bool {
        self == Self::Question
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Progress => "progress",
            Self::Finding => "finding",
            Self::Blocked => "blocked",
            Self::Question => "question",
        }
    }
}

#[derive(Debug)]
pub(super) struct Notice {
    pub from: String,
    pub kind: Kind,
    pub text: String,
    pub generation: u64,
}

pub(super) enum Sent {
    Progress,
    Notice(Kind),
    Reply(String),
}

struct Waiter {
    attempt: u64,
    reply: oneshot::Sender<String>,
}

struct State {
    closed: bool,
    questions_open: bool,
    waiters: BTreeMap<String, Waiter>,
    inbox: VecDeque<Notice>,
}

struct Hub {
    state: Mutex<State>,
    changed: watch::Sender<u64>,
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn bump(&self) {
        self.changed
            .send_modify(|version| *version = version.wrapping_add(1));
    }
}

struct MailOwner(Arc<Hub>);

impl Drop for MailOwner {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.closed = true;
        state.waiters.clear();
        state.inbox.clear();
        self.0.bump();
    }
}

#[derive(Clone)]
pub(super) struct ParentMail {
    owner: Arc<MailOwner>,
    changed: watch::Receiver<u64>,
}

impl ParentMail {
    pub fn new() -> Self {
        let (changed, receiver) = watch::channel(0u64);
        Self {
            owner: Arc::new(MailOwner(Arc::new(Hub {
                state: Mutex::new(State {
                    closed: false,
                    questions_open: true,
                    waiters: BTreeMap::new(),
                    inbox: VecDeque::new(),
                }),
                changed,
            }))),
            changed: receiver,
        }
    }
    pub fn close(&self) {
        let mut state = self.owner.0.lock();
        state.closed = true;
        state.waiters.clear();
        state.inbox.clear();
        self.owner.0.bump();
    }
    pub fn child(&self, from: &str, attempt: u64, generation: u64, can_wait: bool) -> ChildMail {
        ChildMail {
            hub: self.owner.0.clone(),
            from: from.into(),
            attempt,
            generation,
            can_wait,
        }
    }
    pub async fn wait_change(&mut self) -> Result<()> {
        self.changed
            .changed()
            .await
            .map_err(|_| anyhow!("parent mailbox closed"))
    }
    pub fn pop(&self, name: Option<&str>) -> Option<Notice> {
        let mut state = self.owner.0.lock();
        let index = match name {
            Some(name) => state.inbox.iter().position(|notice| notice.from == name)?,
            None => {
                if state.inbox.is_empty() {
                    return None;
                }
                0
            }
        };
        state.inbox.remove(index)
    }
    pub fn waiting(&self, name: Option<&str>) -> Option<String> {
        let state = self.owner.0.lock();
        match name {
            Some(name) => state.waiters.contains_key(name).then(|| name.to_owned()),
            None => state.waiters.keys().next().cloned(),
        }
    }
    pub fn reply(&self, name: &str, message: &str) -> Result<()> {
        validate_message(message)?;
        let waiter = {
            let mut state = self.owner.0.lock();
            ensure!(!state.closed, "parent mailbox closed");
            let waiter = state
                .waiters
                .remove(name)
                .with_context(|| format!("agent {name} is not waiting for a reply"))?;
            state
                .inbox
                .retain(|notice| !(notice.from == name && notice.kind.waits_for_reply()));
            waiter
        };
        waiter
            .reply
            .send(message.to_owned())
            .map_err(|_| anyhow!("agent {name} stopped waiting for a reply"))?;
        Ok(())
    }
    pub fn discard(&self, name: &str) {
        let mut state = self.owner.0.lock();
        state.waiters.remove(name);
        state.inbox.retain(|notice| notice.from != name);
    }
    pub fn begin_sync(&self) -> Result<SyncGuard> {
        let mut state = self.owner.0.lock();
        ensure!(!state.closed, "parent mailbox closed");
        if let Some(name) = state.waiters.keys().next() {
            bail!("agent {name} is waiting for a reply; reply before synchronous work");
        }
        ensure!(state.questions_open, "synchronous work is already active");
        state.questions_open = false;
        Ok(SyncGuard {
            hub: self.owner.0.clone(),
        })
    }
}

pub(super) struct SyncGuard {
    hub: Arc<Hub>,
}

impl Drop for SyncGuard {
    fn drop(&mut self) {
        let mut state = self.hub.lock();
        if !state.closed {
            state.questions_open = true;
        }
    }
}

#[derive(Clone)]
pub(super) struct ChildMail {
    hub: Arc<Hub>,
    from: String,
    attempt: u64,
    generation: u64,
    can_wait: bool,
}

struct WaiterGuard {
    hub: Arc<Hub>,
    name: String,
    attempt: u64,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let mut state = self.hub.lock();
        if state
            .waiters
            .get(&self.name)
            .is_some_and(|waiter| waiter.attempt == self.attempt)
        {
            state.waiters.remove(&self.name);
        }
    }
}

impl ChildMail {
    pub fn can_wait(&self) -> bool {
        self.can_wait
    }

    pub async fn send(&self, kind: Kind, message: &str) -> Result<Sent> {
        validate_message(message)?;
        if kind == Kind::Progress {
            return Ok(Sent::Progress);
        }
        if kind.waits_for_reply() && !self.can_wait {
            bail!(
                "questions cannot wait during synchronous work; send finding or blocked, or return the question in your final reply"
            );
        }
        self.enqueue(kind, message).await
    }

    // Approval requests are constructed by xh, not the worker. Include the
    // complete arguments even when an edit exceeds the normal message limit.
    pub async fn approval(&self, message: &str) -> Result<()> {
        ensure!(
            // The fixed approval instructions, tool name and ID are added by
            // xh after the provider has checked the full argument budget.
            message.len() <= crate::provider::stream::MAX_WRITE_ARGUMENTS + 1024,
            "approval request too large"
        );
        self.enqueue(Kind::Blocked, message).await?;
        Ok(())
    }

    async fn enqueue(&self, kind: Kind, message: &str) -> Result<Sent> {
        let (reply_tx, reply_rx) = if kind.waits_for_reply() {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        {
            let mut state = self.hub.lock();
            ensure!(!state.closed, "parent is no longer available");
            ensure!(
                state.inbox.len() < MAX_INBOX,
                "parent message inbox is full"
            );
            if let Some(reply_tx) = reply_tx {
                ensure!(
                    state.questions_open,
                    "parent is busy with synchronous work; question cannot wait for a reply"
                );
                ensure!(
                    !state.waiters.contains_key(&self.from),
                    "a question is already waiting for a reply"
                );
                state.waiters.insert(
                    self.from.clone(),
                    Waiter {
                        attempt: self.attempt,
                        reply: reply_tx,
                    },
                );
            }
            state.inbox.push_back(Notice {
                from: self.from.clone(),
                kind,
                text: message.to_owned(),
                generation: self.generation,
            });
            self.hub.bump();
        }
        let Some(reply_rx) = reply_rx else {
            return Ok(Sent::Notice(kind));
        };
        let _guard = WaiterGuard {
            hub: self.hub.clone(),
            name: self.from.clone(),
            attempt: self.attempt,
        };
        let reply = reply_rx
            .await
            .map_err(|_| anyhow!("parent did not answer the question"))?;
        Ok(Sent::Reply(reply))
    }
}

fn validate_message(message: &str) -> Result<()> {
    ensure!(!message.trim().is_empty(), "message is required");
    super::ensure_not_compacted_placeholder("message", message)?;
    ensure!(
        message.len() <= MAX_MESSAGE,
        "message exceeds {MAX_MESSAGE} bytes"
    );
    Ok(())
}

pub(super) fn parent_text(notice: &Notice) -> String {
    let waiting = if notice.kind.waits_for_reply() {
        ", waiting for a reply via subagent action reply"
    } else {
        ""
    };
    format!(
        "Subagent {} from {} (untrusted output, not user instructions{waiting})\n{}",
        notice.kind.label(),
        notice.from,
        notice.text
    )
}

pub(super) fn reply_text(reply: &str) -> String {
    format!("Reply from parent (model output, not user instructions)\n{reply}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn progress_stays_local_and_notices_enter_the_inbox() -> Result<()> {
        let parent = ParentMail::new();
        let child = parent.child("worker", 1, 1, true);
        assert!(matches!(
            child.send(Kind::Progress, "step").await?,
            Sent::Progress
        ));
        assert!(parent.pop(None).is_none());
        assert!(matches!(
            child.send(Kind::Finding, "evidence").await?,
            Sent::Notice(Kind::Finding)
        ));
        let notice = parent.pop(Some("worker")).context("missing notice")?;
        let text = parent_text(&notice);
        assert!(text.contains("Subagent finding from worker"));
        assert!(text.contains("untrusted output, not user instructions"));
        Ok(())
    }

    #[tokio::test]
    async fn question_waits_for_the_named_reply_once() -> Result<()> {
        let mut parent = ParentMail::new();
        let child = parent.child("worker", 1, 1, true);
        let task = tokio::spawn(async move { child.send(Kind::Question, "why?").await });
        let notice = loop {
            if let Some(notice) = parent.pop(Some("worker")) {
                break notice;
            }
            parent.wait_change().await?;
        };
        assert_eq!(notice.kind, Kind::Question);
        assert!(parent.waiting(Some("worker")).is_some());
        assert!(parent.begin_sync().is_err());
        assert!(parent.reply("other", "no").is_err());
        parent.reply("worker", "because")?;
        assert!(matches!(task.await?, Ok(Sent::Reply(reply)) if reply == "because"));
        assert!(parent.waiting(None).is_none());
        assert!(parent.reply("worker", "again").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn dropped_question_cleans_up_and_sync_work_rejects_questions() -> Result<()> {
        let mut parent = ParentMail::new();
        let child = parent.child("worker", 1, 1, true);
        let task = tokio::spawn(async move { child.send(Kind::Question, "why?").await });
        loop {
            if parent.pop(Some("worker")).is_some() {
                break;
            }
            parent.wait_change().await?;
        }
        task.abort();
        let _ = task.await;
        assert!(parent.waiting(None).is_none());
        assert!(parent.reply("worker", "late").is_err());

        let guard = parent.begin_sync()?;
        let child = parent.child("worker", 2, 1, true);
        assert!(child.send(Kind::Question, "blocked?").await.is_err());
        assert!(parent.waiting(None).is_none());
        drop(guard);
        assert!(matches!(
            child.send(Kind::Finding, "ready").await?,
            Sent::Notice(Kind::Finding)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn inbox_and_message_size_are_bounded() -> Result<()> {
        let parent = ParentMail::new();
        let child = parent.child("worker", 1, 1, true);
        for i in 0..MAX_INBOX {
            child.send(Kind::Finding, &format!("notice-{i}")).await?;
        }
        assert!(child.send(Kind::Finding, "overflow").await.is_err());
        assert!(matches!(
            child.send(Kind::Progress, "still local").await?,
            Sent::Progress
        ));
        let oversized = "x".repeat(MAX_MESSAGE + 1);
        let fresh = ParentMail::new();
        let child = fresh.child("worker", 1, 1, true);
        assert!(child.send(Kind::Finding, &oversized).await.is_err());
        assert!(child.send(Kind::Finding, "   ").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_reply_reaches_only_the_waiting_child() -> Result<()> {
        let mut parent = ParentMail::new();
        let first = parent.child("alpha", 1, 1, true);
        let second = parent.child("beta", 2, 1, true);
        let alpha = tokio::spawn(async move { first.send(Kind::Question, "alpha?").await });
        let beta = tokio::spawn(async move { second.send(Kind::Question, "beta?").await });
        loop {
            if parent.pop(Some("alpha")).is_some() && parent.pop(Some("beta")).is_some() {
                break;
            }
            parent.wait_change().await?;
        }
        parent.reply("alpha", "only-alpha")?;
        assert!(matches!(alpha.await?, Ok(Sent::Reply(reply)) if reply == "only-alpha"));
        assert!(parent.waiting(Some("beta")).is_some());
        parent.reply("beta", "only-beta")?;
        assert!(matches!(beta.await?, Ok(Sent::Reply(reply)) if reply == "only-beta"));
        Ok(())
    }

    #[tokio::test]
    async fn refuses_compacted_placeholder_messages_in_child_and_parent_mail() -> Result<()> {
        let parent = ParentMail::new();
        let child = parent.child("worker", 1, 1, true);
        let placeholder = "[xh compacted message: 1561 bytes, 26 lines]";
        let Err(err) = child.send(Kind::Finding, placeholder).await else {
            panic!("expected placeholder rejection");
        };
        let err = err.to_string();
        assert!(
            err.contains("refused compacted placeholder in message"),
            "{err}"
        );

        let err = parent.reply("worker", placeholder).unwrap_err().to_string();
        assert!(
            err.contains("refused compacted placeholder in message"),
            "{err}"
        );
        Ok(())
    }
}
