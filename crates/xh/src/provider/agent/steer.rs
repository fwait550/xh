//! Dedicated steering channel for one active asynchronous child attempt.
//! Delivery and finalization share a lock so an acknowledged instruction is
//! either taken at the next safe boundary or rejected once no task is active.
use crate::protocol::validate_prompt;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
};

pub(super) const MAX_PENDING: usize = 64;
pub(super) const MAX_BYTES: usize = 64 * 1024;

struct Active {
    attempt: u64,
    pending: VecDeque<String>,
    bytes: usize,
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

pub(super) struct ParentSteer {
    hub: Arc<Hub>,
}

impl ParentSteer {
    pub fn new() -> Self {
        Self {
            hub: Arc::new(Hub {
                state: Mutex::new(State {
                    closed: false,
                    epochs: BTreeMap::new(),
                    active: BTreeMap::new(),
                }),
            }),
        }
    }
    pub fn child(&self, name: &str, attempt: u64) -> ChildSteer {
        let epoch = self
            .hub
            .lock()
            .epochs
            .get(name)
            .copied()
            .unwrap_or_default();
        ChildSteer {
            hub: self.hub.clone(),
            name: name.into(),
            attempt,
            epoch,
            active: false,
        }
    }
    pub fn steer(&self, name: &str, message: &str) -> Result<()> {
        validate_prompt(message)?;
        let mut state = self.hub.lock();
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
        active.pending.push_back(message.to_owned());
        active.bytes += message.len();
        Ok(())
    }
    pub fn discard(&self, name: &str) {
        let mut state = self.hub.lock();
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

impl Drop for ParentSteer {
    fn drop(&mut self) {
        let mut state = self.hub.lock();
        state.closed = true;
        state.active.clear();
    }
}

pub(super) struct ChildSteer {
    hub: Arc<Hub>,
    name: String,
    attempt: u64,
    epoch: u64,
    active: bool,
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
        state.active.insert(
            self.name.clone(),
            Active {
                attempt: self.attempt,
                pending: VecDeque::new(),
                bytes: 0,
            },
        );
        self.active = true;
        Ok(())
    }
    pub fn take(&mut self) -> Vec<String> {
        if !self.active {
            return Vec::new();
        }
        let mut state = self.hub.lock();
        let Some(active) = state.active.get_mut(&self.name) else {
            self.active = false;
            return Vec::new();
        };
        if active.attempt != self.attempt {
            self.active = false;
            return Vec::new();
        }
        if active.pending.is_empty() {
            return Vec::new();
        }
        active.bytes = 0;
        active.pending.drain(..).collect()
    }
    pub fn finish_or_take(&mut self) -> Option<Vec<String>> {
        if !self.active {
            return None;
        }
        let mut state = self.hub.lock();
        let Some(active) = state.active.get_mut(&self.name) else {
            self.active = false;
            return None;
        };
        if active.attempt != self.attempt {
            self.active = false;
            return None;
        }
        if !active.pending.is_empty() {
            active.bytes = 0;
            return Some(active.pending.drain(..).collect());
        }
        state.active.remove(&self.name);
        self.active = false;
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
        assert_eq!(first.take(), ["first", "second"]);
        parent.steer("worker", "third")?;
        assert_eq!(first.finish_or_take(), Some(vec!["third".into()]));
        parent.steer("worker", "fourth")?;
        assert_eq!(first.finish_or_take(), Some(vec!["fourth".into()]));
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
        assert_eq!(next.finish_or_take(), Some(vec!["next-input".into()]));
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
}
