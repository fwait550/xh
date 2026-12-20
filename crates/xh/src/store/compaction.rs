//! Durable summaries keyed by the exact immutable branch cutoff node.
use super::{Store, tree};
use crate::compaction::{ApplicableSummary, BranchContext, SummaryRecord};
use crate::protocol::Status;
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use std::collections::HashMap;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS compactions (
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    cutoff TEXT NOT NULL,
    summary TEXT NOT NULL,
    model TEXT NOT NULL,
    covered_turns INTEGER NOT NULL,
    PRIMARY KEY(session,cutoff)
);";

impl Store {
    /// Load the complete branch (not just the 64-turn UI page) and select the
    /// longest stored summary whose exact cutoff node is still on that branch.
    pub(crate) async fn branch_context(&self, session: &str) -> Result<BranchContext> {
        let session = session.to_owned();
        self.run(move |db| branch_context(db, &session)).await
    }

    /// Atomically persist a summary only if its cutoff node is still present
    /// in the current branch. Old summaries for other cutoffs are untouched.
    pub(crate) async fn save_summary(&self, session: &str, record: SummaryRecord) -> Result<()> {
        let session = session.to_owned();
        self.run(move |db| {
            let tx = db.transaction()?;
            let branch = tree::branch(&tx, &session)?;
            let index = branch
                .iter()
                .position(|(node, _)| node == &record.cutoff)
                .context("branch changed during compaction; summary not saved")?;
            ensure!(
                branch[index].1.status == Status::Completed,
                "branch changed during compaction; summary not saved"
            );
            ensure!(
                !record.model.is_empty() && record.summary.trim() == record.summary,
                "invalid summary record"
            );
            let covered: usize = branch[..=index]
                .iter()
                .filter(|(_, turn)| turn.status == Status::Completed)
                .count();
            ensure!(
                covered == record.covered_turns,
                "branch changed during compaction; summary not saved"
            );
            tx.execute(
                "INSERT INTO compactions(session,cutoff,summary,model,covered_turns)
                 VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT(session,cutoff) DO UPDATE SET
                    summary=excluded.summary, model=excluded.model,
                    covered_turns=excluded.covered_turns",
                params![
                    session,
                    record.cutoff,
                    record.summary,
                    record.model,
                    record.covered_turns as i64
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Cheap check so sessions that never compacted keep the ordinary request
    /// path free of extra branch queries.
    pub(crate) async fn has_summaries(&self, session: &str) -> Result<bool> {
        let session = session.to_owned();
        self.run(move |db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM compactions WHERE session=?)",
                [session],
                |row| row.get(0),
            )?)
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn summary_count(&self, session: &str) -> Result<usize> {
        let session = session.to_owned();
        self.run(move |db| {
            Ok(db.query_row(
                "SELECT count(*) FROM compactions WHERE session=?",
                [session],
                |row| row.get(0),
            )?)
        })
        .await
    }
}

fn branch_context(db: &rusqlite::Connection, session: &str) -> Result<BranchContext> {
    let branch = tree::branch(db, session)?;
    let (nodes, turns): (Vec<_>, Vec<_>) = branch.into_iter().unzip();
    let mut stored = HashMap::new();
    let mut stmt =
        db.prepare("SELECT cutoff,summary,model,covered_turns FROM compactions WHERE session=?")?;
    let mut rows = stmt.query([session])?;
    while let Some(row) = rows.next()? {
        let record = SummaryRecord {
            cutoff: row.get(0)?,
            summary: row.get(1)?,
            model: row.get(2)?,
            covered_turns: row.get::<_, i64>(3)?.max(0) as usize,
        };
        stored.insert(record.cutoff.clone(), record);
    }
    let summary = nodes.iter().enumerate().rev().find_map(|(index, node)| {
        if turns[index].status != Status::Completed {
            return None;
        }
        let record = stored.remove(node)?;
        Some(ApplicableSummary {
            covered_turns: record.covered_turns,
            record,
            chain_index: index,
        })
    });
    Ok(BranchContext {
        turns,
        nodes,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::{KEEP_RECENT_TURNS, Plan, plan};
    use crate::protocol::{Change, Event, ToolStatus, ToolStep};

    async fn add_turn(store: &Store, session: &str, seq: &mut u64, id: &str, with_tool: bool) {
        let mut next = |change: Change| {
            *seq += 1;
            Event { seq: *seq, change }
        };
        let queued = next(Change::Queued {
            id: id.into(),
            prompt: format!("question {id}"),
        });
        store.append(session, &queued).await.unwrap();
        let started = next(Change::Started { id: id.into() });
        store.append(session, &started).await.unwrap();
        if with_tool {
            let begin = next(Change::Tool {
                id: id.into(),
                step: ToolStep {
                    agent: None,
                    at: Default::default(),
                    index: 0,
                    name: "read".into(),
                    status: ToolStatus::Running,
                },
            });
            store.append(session, &begin).await.unwrap();
            let done = next(Change::Tool {
                id: id.into(),
                step: ToolStep {
                    agent: None,
                    at: Default::default(),
                    index: 0,
                    name: "read".into(),
                    status: ToolStatus::Done,
                },
            });
            store.append(session, &done).await.unwrap();
        }
        let delta = next(Change::Delta {
            id: id.into(),
            text: format!("answer {id}"),
        });
        store.append(session, &delta).await.unwrap();
        let finished = next(Change::Finished {
            id: id.into(),
            status: Status::Completed,
            error: None,
        });
        store.append(session, &finished).await.unwrap();
    }

    async fn init(store: &Store, session: &str) {
        store
            .create(session, "test", None, None, None)
            .await
            .unwrap();
    }

    async fn save_planned(store: &Store, session: &str) -> crate::compaction::CompactionPlan {
        let context = store.branch_context(session).await.unwrap();
        let Plan::Ready(plan) = plan(&context) else {
            panic!("expected plan");
        };
        store
            .save_summary(
                session,
                SummaryRecord {
                    cutoff: plan.cutoff.clone(),
                    summary: "stored summary".into(),
                    model: "model".into(),
                    covered_turns: plan.covered_turns,
                },
            )
            .await
            .unwrap();
        plan
    }

    #[tokio::test]
    async fn summary_survives_restart_and_history_aging_out_of_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let db = Store::open(path.clone()).await.unwrap();
        init(&db, "s").await;
        let mut seq = 0;
        for id in ["a", "b", "c"] {
            add_turn(&db, "s", &mut seq, id, false).await;
        }
        let first = save_planned(&db, "s").await;
        assert_eq!(first.covered_turns, 1);
        // The page holds the newest 64 turns, so the summarized turn is no
        // longer present after enough new history.
        for index in 0..65 {
            add_turn(&db, "s", &mut seq, &format!("n{index}"), false).await;
        }
        assert_eq!(db.history("s", None).await.unwrap().len(), 64);

        // Reopen the database: no in-memory state bridges the restart.
        drop(db);
        let db = Store::open(path).await.unwrap();
        let context = db.branch_context("s").await.unwrap();
        let summary = context.summary.as_ref().expect("summary should apply");
        assert_eq!(summary.record.summary, "stored summary");
        assert_eq!(summary.covered_turns, 1);
        assert_eq!(context.completed_count(), 68);
        assert_eq!(db.summary_count("s").await.unwrap(), 1);

        // A new plan incrementally reuses the old summary even though its
        // cutoff turn is outside the 64-turn window.
        let Plan::Ready(plan) = plan(&context) else {
            panic!("expected plan");
        };
        assert_eq!(plan.previous_covered, 1);
        assert_eq!(plan.covered_turns, 68 - KEEP_RECENT_TURNS);
        assert_eq!(plan.previous_summary.as_deref(), Some("stored summary"));
    }

    #[tokio::test]
    async fn summary_matches_only_exact_branch_prefix_and_tool_boundary() {
        let db = Store::open(":memory:".into()).await.unwrap();
        init(&db, "s").await;
        let mut seq = 0;
        for (id, tool) in [
            ("a", false),
            ("b", false),
            ("c", true),
            ("d", false),
            ("e", false),
        ] {
            add_turn(&db, "s", &mut seq, id, tool).await;
        }
        let plan = save_planned(&db, "s").await;
        assert_eq!(plan.cutoff, "c:a");
        assert!(db.branch_context("s").await.unwrap().summary.is_some());

        // Selecting a tool inside a covered turn changes the exact cutoff node.
        let (tree_seq, _, _) = db.tree("s".into()).await.unwrap();
        db.navigate("s".into(), tree_seq, "c:t0".into())
            .await
            .unwrap();
        assert!(db.branch_context("s").await.unwrap().summary.is_none());
        let (tree_seq, _, _) = db.tree("s".into()).await.unwrap();
        db.navigate("s".into(), tree_seq, "b:a".into())
            .await
            .unwrap();
        assert!(db.branch_context("s").await.unwrap().summary.is_none());

        // Navigating back to the old branch makes the saved summary reusable.
        let (tree_seq, _, _) = db.tree("s".into()).await.unwrap();
        db.navigate("s".into(), tree_seq, "e:a".into())
            .await
            .unwrap();
        assert!(db.branch_context("s").await.unwrap().summary.is_some());

        // A stale cutoff from another branch and a wrong covered count cannot
        // be persisted against the current branch.
        let wrong = SummaryRecord {
            cutoff: "c:t0".into(),
            summary: "wrong boundary".into(),
            model: "model".into(),
            covered_turns: 3,
        };
        assert!(db.save_summary("s", wrong).await.is_err());
        let stale = SummaryRecord {
            cutoff: plan.cutoff.clone(),
            summary: "stale count".into(),
            model: "model".into(),
            covered_turns: 2,
        };
        assert!(db.save_summary("s", stale).await.is_err());
    }
}
