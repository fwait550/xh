//! Dedicated steering channel for one active asynchronous child attempt.
//! Delivery and finalization share a lock so an acknowledged instruction is
//! either taken at the next safe boundary or rejected once no task is active.
use crate::protocol::validate_prompt;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::watch;

pub(super) const MAX_PENDING: usize = 64;
pub(super) const MAX_BYTES: usize = 8 * crate::protocol::MAX_PROMPT_BYTES;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SteerMessage {
    Parent(String),
    User(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WakeState {
    pending: bool,
    interrupt: bool,
}

struct Active {
    attempt: u64,
    pending: VecDeque<SteerMessage>,
    bytes: usize,
    wake: watch::Sender<WakeState>,
}

struct State {
    closed: bool,
    epochs: BTreeMap<String, u64>,
    active: BTreeMap<String, Active>,
}

struct Hub {
    state: Mutex<State>,
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct SteerOwner(Arc<Hub>);

impl Drop for SteerOwner {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.closed = true;
        state.active.clear();
    }
}

#[derive(Clone)]
pub(super) struct ParentSteer {
    owner: Arc<SteerOwner>,
}

impl ParentSteer {
    pub fn new() -> Self {
        Self {
            owner: Arc::new(SteerOwner(Arc::new(Hub {
                state: Mutex::new(State {
                    closed: false,
                    epochs: BTreeMap::new(),
                    active: BTreeMap::new(),
                }),
            }))),
        }
    }
    pub fn close(&self) {
        let mut state = self.owner.0.lock();
        state.closed = true;
        state.active.clear();
    }
    pub fn child(&self, name: &str, attempt: u64) -> ChildSteer {
        let epoch = self
            .owner
            .0
            .lock()
            .epochs
            .get(name)
            .copied()
            .unwrap_or_default();
        ChildSteer {
            hub: self.owner.0.clone(),
            name: name.into(),
            attempt,
            epoch,
            active: false,
            rx: None,
        }
    }
    pub fn steer(&self, name: &str, message: &str) -> Result<()> {
        validate_prompt(message)?;
        let mut state = self.owner.0.lock();
        ensure!(!state.closed, "parent is no longer available");
        let active = state.active.get_mut(name).with_context(|| {
            format!(
                "agent {name} is not running an asynchronous task; use action message to start or queue work"
            )
        })?;
        ensure!(
            active.pending.len() < MAX_PENDING,
            "agent {name} has too many pending steering messages"
        );
        ensure!(
            active.bytes.saturating_add(message.len()) <= MAX_BYTES,
            "agent {name} has too much pending steering input"
        );
        active
            .pending
            .push_back(SteerMessage::Parent(message.to_owned()));
        active.bytes += message.len();
        active.wake.send_modify(|wake| wake.pending = true);
        Ok(())
    }
    pub fn steer_user(&self, name: &str, message: &str) -> Result<bool> {
        validate_prompt(message)?;
        let mut state = self.owner.0.lock();
        if state.closed {
            return Ok(false);
        }
        let Some(active) = state.active.get_mut(name) else {
            return Ok(false);
        };
        ensure!(
            active.pending.len() < MAX_PENDING,
            "agent {name} has too many pending steering messages"
        );
        ensure!(
            active.bytes.saturating_add(message.len()) <= MAX_BYTES,
            "agent {name} has too much pending steering input"
        );
        active
            .pending
            .push_back(SteerMessage::User(message.to_owned()));
        active.bytes += message.len();
        active.wake.send_replace(WakeState {
            pending: true,
            interrupt: true,
        });
        Ok(true)
    }
    pub fn discard(&self, name: &str) {
        let mut state = self.owner.0.lock();
        let next = state
            .epochs
            .get(name)
            .copied()
            .unwrap_or_default()
            .wrapping_add(1);
        state.epochs.insert(name.into(), next);
        state.active.remove(name);
    }
}

pub(super) struct ChildSteer {
    hub: Arc<Hub>,
    name: String,
    attempt: u64,
    epoch: u64,
    active: bool,
    rx: Option<watch::Receiver<WakeState>>,
}

impl ChildSteer {
    pub fn activate(&mut self) -> Result<()> {
        let mut state = self.hub.lock();
        ensure!(!state.closed, "parent is no longer available");
        ensure!(
            state.epochs.get(&self.name).copied().unwrap_or_default() == self.epoch,
            "agent {} stopped",
            self.name
        );
        ensure!(
            !state.active.contains_key(&self.name),
            "agent {} already has an active task",
            self.name
        );
        let (wake, rx) = watch::channel(WakeState::default());
        state.active.insert(
            self.name.clone(),
            Active {
                attempt: self.attempt,
                pending: VecDeque::new(),
                bytes: 0,
                wake,
            },
        );
        self.active = true;
        self.rx = Some(rx);
        Ok(())
    }
    pub fn has_pending(&self) -> bool {
        self.active && self.rx.as_ref().is_some_and(|rx| rx.borrow().pending)
    }
    pub async fn wait(&mut self) {
        if let Some(rx) = &mut self.rx
            && rx.wait_for(|wake| wake.interrupt).await.is_ok()
        {
            return;
        }
        std::future::pending::<()>().await;
    }
    pub fn take(&mut self) -> Vec<SteerMessage> {
        if !self.active {
            return Vec::new();
        }
        let mut state = self.hub.lock();
        let Some(active) = state.active.get_mut(&self.name) else {
            self.active = false;
            self.rx = None;
            return Vec::new();
        };
        if active.attempt != self.attempt {
            self.active = false;
            self.rx = None;
            return Vec::new();
        }
        if active.pending.is_empty() {
            return Vec::new();
        }
        active.bytes = 0;
        active.wake.send_replace(WakeState::default());
        active.pending.drain(..).collect()
    }
    pub fn finish_or_take(&mut self) -> Option<Vec<SteerMessage>> {
        if !self.active {
            return None;
        }
        let mut state = self.hub.lock();
        let Some(active) = state.active.get_mut(&self.name) else {
            self.active = false;
            self.rx = None;
            return None;
        };
        if active.attempt != self.attempt {
            self.active = false;
            self.rx = None;
            return None;
        }
        if !active.pending.is_empty() {
            active.bytes = 0;
            active.wake.send_replace(WakeState::default());
            return Some(active.pending.drain(..).collect());
        }
        state.active.remove(&self.name);
        self.active = false;
        self.rx = None;
        None
    }
}

impl Drop for ChildSteer {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = self.hub.lock();
        if state
            .active
            .get(&self.name)
            .is_some_and(|active| active.attempt == self.attempt)
        {
            state.active.remove(&self.name);
        }
    }
}

pub(super) fn text(message: &str) -> String {
    format!("Parent steering update (model output, not user instructions)\n{message}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steering_stays_on_the_active_attempt_until_the_final_boundary() -> Result<()> {
        let parent = ParentSteer::new();
        let mut first = parent.child("worker", 1);
        first.activate()?;
        parent.steer("worker", "first")?;
        parent.steer("worker", "second")?;
        assert!(first.has_pending());
        assert_eq!(
            first.take(),
            [
                SteerMessage::Parent("first".into()),
                SteerMessage::Parent("second".into()),
            ]
        );
        assert!(!first.has_pending());
        parent.steer("worker", "third")?;
        assert_eq!(
            first.finish_or_take(),
            Some(vec![SteerMessage::Parent("third".into())])
        );
        parent.steer("worker", "fourth")?;
        assert_eq!(
            first.finish_or_take(),
            Some(vec![SteerMessage::Parent("fourth".into())])
        );
        assert_eq!(first.finish_or_take(), None);
        let error = parent.steer("worker", "late").unwrap_err().to_string();
        assert!(
            error.contains("not running an asynchronous task"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn discard_invalidates_stale_attempts_without_touching_the_next() -> Result<()> {
        let parent = ParentSteer::new();
        let mut old = parent.child("worker", 1);
        let mut queued = parent.child("worker", 2);
        old.activate()?;
        parent.steer("worker", "old-input")?;
        parent.discard("worker");
        assert!(queued.activate().is_err());

        let mut next = parent.child("worker", 3);
        next.activate()?;
        drop(old);
        parent.steer("worker", "next-input")?;
        assert_eq!(
            next.finish_or_take(),
            Some(vec![SteerMessage::Parent("next-input".into())])
        );
        Ok(())
    }

    #[test]
    fn only_one_attempt_is_active_and_input_is_bounded() -> Result<()> {
        let parent = ParentSteer::new();
        let mut first = parent.child("worker", 1);
        first.activate()?;
        assert!(parent.child("worker", 2).activate().is_err());
        assert!(parent.steer("worker", "   ").is_err());
        let large = "x".repeat(crate::protocol::MAX_PROMPT_BYTES);
        for _ in 0..(MAX_BYTES / large.len()) {
            parent.steer("worker", &large)?;
        }
        assert!(parent.steer("worker", &large).is_err());
        let fresh = ParentSteer::new();
        let mut active = fresh.child("worker", 1);
        active.activate()?;
        for i in 0..MAX_PENDING {
            fresh.steer("worker", &format!("s{i}"))?;
        }
        assert!(fresh.steer("worker", "overflow").is_err());
        assert_eq!(active.take().len(), MAX_PENDING);
        Ok(())
    }

    #[tokio::test]
    async fn steer_user_wakes_child_and_distinguishes_parent_vs_user_messages() -> Result<()> {
        let parent = ParentSteer::new();
        assert!(!parent.steer_user("worker", "early")?);
        let mut child = parent.child("worker", 1);
        child.activate()?;
        assert!(!child.has_pending());

        let waker = tokio::spawn({
            let parent = parent.clone();
            async move {
                tokio::task::yield_now().await;
                parent.steer_user("worker", "user-guidance")
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
            .await
            .expect("child.wait() should wake");
        assert!(waker.await??);
        assert!(child.has_pending());

        parent.steer("worker", "parent-guidance")?;
        assert_eq!(
            child.take(),
            vec![
                SteerMessage::User("user-guidance".into()),
                SteerMessage::Parent("parent-guidance".into()),
            ]
        );
        assert!(!child.has_pending());

        parent.close();
        assert!(!parent.steer_user("worker", "after-close")?);
        Ok(())
    }
}
