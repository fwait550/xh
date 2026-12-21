//! Temporary per-agent approval requests. Nothing here survives a restart;
//! callers cancel or drop a request when work stops.
use crate::protocol::AgentApproval;
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{oneshot, watch};

struct Inner {
    pending: Mutex<HashMap<String, (AgentApproval, oneshot::Sender<bool>)>>,
    notify: watch::Sender<bool>,
}

#[derive(Clone)]
pub(crate) struct Approvals {
    inner: Arc<Inner>,
}

pub(crate) struct Pending {
    pub info: AgentApproval,
    name: String,
    receiver: Option<oneshot::Receiver<bool>>,
    inner: Arc<Inner>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        let Ok(mut pending) = self.inner.pending.lock() else {
            return;
        };
        let current = pending
            .get(&self.name)
            .is_some_and(|(info, _)| info.id == self.info.id);
        if !current {
            return;
        }
        pending.remove(&self.name);
        drop(pending);
        self.inner.notify.send_modify(|_| {});
    }
}

impl Pending {
    /// Only an explicit approval succeeds. Denial, cancellation and a closed
    /// requester channel all fail the waiting work.
    pub async fn wait(mut self) -> Result<()> {
        let receiver = self
            .receiver
            .take()
            .ok_or_else(|| anyhow!("approval already consumed"))?;
        match receiver.await {
            Ok(true) => Ok(()),
            Ok(false) => Err(anyhow!("approval denied")),
            Err(_) => Err(anyhow!("approval cancelled")),
        }
    }
}

impl Approvals {
    pub fn new(notify: watch::Sender<bool>) -> Self {
        Self {
            inner: Arc::new(Inner {
                pending: Mutex::new(HashMap::new()),
                notify,
            }),
        }
    }

    pub fn request(
        &self,
        name: &str,
        tool: &str,
        summary: &str,
        user_only: bool,
    ) -> Result<Pending> {
        let mut pending = self
            .inner
            .pending
            .lock()
            .map_err(|_| anyhow!("approval table failed"))?;
        ensure!(
            !pending.contains_key(name),
            "agent already has a pending approval"
        );
        let id = crate::new_id();
        let info = AgentApproval {
            id,
            tool: tool.to_owned(),
            summary: summary.to_owned(),
            user_only,
        };
        let (sender, receiver) = oneshot::channel();
        pending.insert(name.to_owned(), (info.clone(), sender));
        drop(pending);
        self.inner.notify.send_modify(|_| {});
        Ok(Pending {
            info,
            name: name.to_owned(),
            receiver: Some(receiver),
            inner: self.inner.clone(),
        })
    }

    pub fn get(&self, name: &str) -> Option<AgentApproval> {
        let pending = self.inner.pending.lock().ok()?;
        pending.get(name).map(|(info, _)| info.clone())
    }

    pub fn decide(&self, name: &str, id: &str, allow: bool, by_user: bool) -> Result<()> {
        let mut pending = self
            .inner
            .pending
            .lock()
            .map_err(|_| anyhow!("approval table failed"))?;
        let (info, _) = pending
            .get(name)
            .ok_or_else(|| anyhow!("approval request is no longer pending"))?;
        ensure!(
            info.id == id,
            "approval request expired or ID does not match"
        );
        ensure!(!info.user_only || by_user, "approval requires the user");
        let (_, sender) = pending
            .remove(name)
            .ok_or_else(|| anyhow!("approval request is no longer pending"))?;
        drop(pending);
        self.inner.notify.send_modify(|_| {});
        sender
            .send(allow)
            .map_err(|_| anyhow!("approval requester is gone"))?;
        Ok(())
    }

    pub fn cancel(&self, name: &str) {
        let Ok(mut pending) = self.inner.pending.lock() else {
            return;
        };
        if pending.remove(name).is_none() {
            return;
        }
        drop(pending);
        self.inner.notify.send_modify(|_| {});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn request_is_unique_single_pending_and_keeps_summary_verbatim() -> Result<()> {
        let (notify, _) = watch::channel(false);
        let approvals = Approvals::new(notify);
        let first = approvals.request("worker", "shell", "run cargo test", false)?;
        let first_id = first.info.id.clone();
        assert_eq!(first.info.tool, "shell");
        assert_eq!(first.info.summary, "run cargo test");
        assert!(!first.info.user_only);
        assert!(!first.info.id.is_empty());
        assert_eq!(approvals.get("worker"), Some(first.info.clone()));
        assert!(
            approvals
                .request("worker", "edit", "another request", false)
                .is_err()
        );
        assert_eq!(approvals.get("worker"), Some(first.info.clone()));
        drop(first);
        assert_eq!(approvals.get("worker"), None);

        let second = approvals.request("worker", "shell", "run cargo fmt", false)?;
        assert_ne!(second.info.id, first_id);
        Ok(())
    }

    #[tokio::test]
    async fn approve_consumes_once_and_wrong_id_is_rejected() -> Result<()> {
        let (notify, _) = watch::channel(false);
        let approvals = Approvals::new(notify);
        let pending = approvals.request("worker", "shell", "run tests", false)?;
        assert!(approvals.decide("worker", "wrong-id", true, true).is_err());
        assert!(approvals.get("worker").is_some());
        approvals.decide("worker", &pending.info.id, true, true)?;
        assert_eq!(approvals.get("worker"), None);
        assert!(
            approvals
                .decide("worker", &pending.info.id, true, true)
                .is_err()
        );
        pending.wait().await?;
        Ok(())
    }

    #[tokio::test]
    async fn deny_reports_error_and_clears_pending() -> Result<()> {
        let (notify, _) = watch::channel(false);
        let approvals = Approvals::new(notify);
        let pending = approvals.request("worker", "shell", "delete files", false)?;
        approvals.decide("worker", &pending.info.id, false, true)?;
        assert_eq!(approvals.get("worker"), None);
        assert!(pending.wait().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn user_only_cannot_be_approved_by_non_user() -> Result<()> {
        let (notify, _) = watch::channel(false);
        let approvals = Approvals::new(notify);
        let pending = approvals.request("worker", "shell", "push changes", true)?;
        assert!(
            approvals
                .decide("worker", &pending.info.id, true, false)
                .is_err()
        );
        assert_eq!(approvals.get("worker"), Some(pending.info.clone()));
        approvals.decide("worker", &pending.info.id, true, true)?;
        pending.wait().await?;
        Ok(())
    }

    #[tokio::test]
    async fn non_user_only_may_be_approved_by_parent() -> Result<()> {
        let (notify, _) = watch::channel(false);
        let approvals = Approvals::new(notify);
        let pending = approvals.request("worker", "shell", "read files", false)?;
        approvals.decide("worker", &pending.info.id, true, false)?;
        pending.wait().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cancel_closes_wait_and_old_drop_or_id_cannot_break_new_request() -> Result<()> {
        let (notify, _) = watch::channel(false);
        let approvals = Approvals::new(notify);
        let old = approvals.request("worker", "shell", "old request", false)?;
        let old_id = old.info.id.clone();
        approvals.cancel("worker");
        assert_eq!(approvals.get("worker"), None);

        let fresh = approvals.request("worker", "shell", "new request", true)?;
        assert_ne!(fresh.info.id, old_id);
        let fresh_info = fresh.info.clone();

        // Dropping the cancelled request must not remove the replacement.
        drop(old);
        assert_eq!(approvals.get("worker"), Some(fresh_info.clone()));
        // The stale ID is rejected and leaves the replacement pending.
        assert!(approvals.decide("worker", &old_id, true, true).is_err());
        assert_eq!(approvals.get("worker"), Some(fresh_info));
        Ok(())
    }

    #[tokio::test]
    async fn wait_fails_when_request_is_cancelled() -> Result<()> {
        let (notify, _) = watch::channel(false);
        let approvals = Approvals::new(notify);
        let pending = approvals.request("worker", "shell", "cancel me", false)?;
        approvals.cancel("worker");
        assert!(pending.wait().await.is_err());
        assert_eq!(approvals.get("worker"), None);
        Ok(())
    }

    #[tokio::test]
    async fn roster_notifies_on_every_pending_change() -> Result<()> {
        let (notify, mut updates) = watch::channel(false);
        updates.borrow_and_update();
        let approvals = Approvals::new(notify);
        let pending = approvals.request("worker", "shell", "run tests", false)?;
        assert!(updates.has_changed()?);
        updates.borrow_and_update();
        approvals.decide("worker", &pending.info.id, true, true)?;
        assert!(updates.has_changed()?);
        updates.borrow_and_update();
        pending.wait().await?;

        let pending = approvals.request("worker", "shell", "run tests", false)?;
        updates.borrow_and_update();
        approvals.cancel("worker");
        assert!(updates.has_changed()?);
        updates.borrow_and_update();
        assert!(pending.wait().await.is_err());

        let pending = approvals.request("worker", "shell", "run tests", false)?;
        updates.borrow_and_update();
        drop(pending);
        assert!(updates.has_changed()?);
        Ok(())
    }
}
