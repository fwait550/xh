//! Durable summaries keyed by the exact immutable branch cutoff node.
use super::{Store, read_turn, tree};
use crate::compaction::{ApplicableSummary, BranchContext, ModelContext, SummaryRecord};
use crate::protocol::Status;
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};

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
        self.read(move |db| branch_context(db, &session)).await
    }

    /// Main-model context for `current`: the effective summary plus the
    /// complete completed suffix on this branch before `current` (or through
    /// it when `include_current` is set for estimation). Ancestor payloads
    /// before the summary cutoff are never read.
    pub(crate) async fn model_context(
        &self,
        session: &str,
        current: &str,
        include_current: bool,
    ) -> Result<ModelContext> {
        let (session, current) = (session.to_owned(), current.to_owned());
        self.read(move |db| model_context(db, &session, &current, include_current))
            .await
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

fn load_summaries(
    db: &rusqlite::Connection,
    session: &str,
) -> Result<HashMap<String, SummaryRecord>> {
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
    Ok(stored)
}

fn branch_context(db: &rusqlite::Connection, session: &str) -> Result<BranchContext> {
    let branch = tree::branch(db, session)?;
    let (nodes, turns): (Vec<_>, Vec<_>) = branch.into_iter().unzip();
    let stored = load_summaries(db, session)?;
    let summary = nodes.iter().enumerate().rev().find_map(|(index, node)| {
        if turns[index].status != Status::Completed {
            return None;
        }
        let record = stored.get(node)?.clone();
        Some(ApplicableSummary {
            covered_turns: record.covered_turns,
            record,
        })
    });
    Ok(BranchContext {
        turns,
        nodes,
        summary,
    })
}

fn has_turn_execution(db: &rusqlite::Connection, session: &str, turn_id: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM turn_executions WHERE session=?1 AND turn=?2)",
        params![session, turn_id],
        |row| row.get(0),
    )?)
}

fn turn_in_model_context(
    db: &rusqlite::Connection,
    session: &str,
    turn: &crate::protocol::Turn,
) -> Result<bool> {
    match turn.status {
        Status::Completed => Ok(true),
        Status::Cancelled | Status::Interrupted => Ok(!turn.output.is_empty()
            || !turn.tools.is_empty()
            || has_turn_execution(db, session, &turn.id)?),
        Status::Queued | Status::Running => Ok(false),
    }
}

fn model_context(
    db: &rusqlite::Connection,
    session: &str,
    current: &str,
    include_current: bool,
) -> Result<ModelContext> {
    if let Some(parent) = tree::parent_node(db, session, current)? {
        let mut cursor = if include_current {
            format!("{current}:a")
        } else {
            parent
        };
        let mut seen = HashSet::new();
        let mut context = ModelContext::default();
        let mut lookup = db.prepare_cached(
            "SELECT summary,model,covered_turns FROM compactions WHERE session=? AND cutoff=?",
        )?;
        while !cursor.is_empty() {
            ensure!(seen.insert(cursor.clone()), "branch cursor cycle");
            if let Some(record) = lookup
                .query_row([session, &cursor], |row| {
                    Ok(SummaryRecord {
                        cutoff: cursor.clone(),
                        summary: row.get(0)?,
                        model: row.get(1)?,
                        covered_turns: row.get(2)?,
                    })
                })
                .optional()?
            {
                context.summary = Some(record);
                break;
            }
            let (turn, parent) = tree::node_turn(db, session, &cursor)?;
            if turn_in_model_context(db, session, &turn)? {
                context.turns.push(turn);
            }
            cursor = parent;
        }
        context.turns.reverse();
        return Ok(context);
    }
    ensure!(
        tree::head(db, session)?.is_none(),
        "turn is not attached to the active branch"
    );
    // Before the first fork the session is linear. Select only the suffix
    // following the latest summary. Future queued turns are never included.
    let ordinal: i64 = db.query_row(
        "SELECT ordinal FROM turns WHERE session=? AND id=?",
        [session, current],
        |row| row.get(0),
    )?;
    let end = ordinal - i64::from(!include_current);
    let best=db.query_row("SELECT t.ordinal,c.cutoff,c.summary,c.model,c.covered_turns
        FROM compactions c JOIN turns t ON t.session=c.session AND t.id=substr(c.cutoff,1,length(c.cutoff)-2)
        WHERE c.session=? AND c.cutoff LIKE '%:a' AND t.status='completed' AND t.ordinal<=?
        ORDER BY t.ordinal DESC LIMIT 1",params![session,end],|row|Ok((row.get::<_,i64>(0)?,SummaryRecord{cutoff:row.get(1)?,summary:row.get(2)?,model:row.get(3)?,covered_turns:row.get(4)?}))).optional()?;
    let (start, summary) = best.map_or((0, None), |(ordinal, record)| (ordinal, Some(record)));
    let turns = db
        .prepare_cached(
            "SELECT t.id,t.prompt,t.output,t.status,t.error,t.tools,t.choice,t.context_tokens,t.guidance,t.max_requests,t.stats,t.agent
             FROM turns t
             WHERE t.session=? AND t.ordinal>? AND t.ordinal<=?
               AND (
                   t.status='completed'
                   OR (
                       t.status IN ('cancelled','interrupted')
                       AND (
                           t.output != ''
                           OR (t.tools != '[]' AND t.tools != '')
                           OR EXISTS(
                               SELECT 1 FROM turn_executions te
                               WHERE te.session=t.session AND te.turn=t.id
                           )
                       )
                   )
               )
             ORDER BY t.ordinal",
        )?
        .query_map(params![session, start, end], read_turn)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ModelContext { summary, turns })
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
            agent: None,
            prompt: format!("question {id}"),
            max_requests: None,
            steering: false,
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
            stats: None,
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

        // The summarized turn's raw payload is outside the model context and
        // is not read when an effective summary exists.
        db.run(|db| {
            db.execute(
                "UPDATE turns SET prompt='CORRUPT-OLD', output='CORRUPT-OLD'
                 WHERE session='s' AND id='a'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let model = db.model_context("s", "n64", false).await.unwrap();
        assert_eq!(model.summary.as_ref().unwrap().summary, "stored summary");
        assert_eq!(model.turns.len(), 66);
        assert_eq!(model.turns[0].prompt, "question b");
        assert_eq!(model.turns.last().unwrap().prompt, "question n63");
        assert!(model.turns.iter().all(|turn| turn.prompt != "question a"));
        let through = db.model_context("s", "n64", true).await.unwrap();
        assert_eq!(through.turns.len(), 67);
        assert_eq!(through.turns.last().unwrap().prompt, "question n64");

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
    async fn model_context_excludes_queued_and_other_branch_turns() {
        let db = Store::open(":memory:".into()).await.unwrap();
        init(&db, "s").await;
        let mut seq = 0;
        for id in ["a", "b", "c"] {
            add_turn(&db, "s", &mut seq, id, false).await;
        }
        let (tree_seq, _, _) = db.tree("s".into()).await.unwrap();
        db.navigate("s".into(), tree_seq, "b:a".into())
            .await
            .unwrap();
        let mut seq = db.load("s").await.unwrap().seq;
        for id in ["q1", "q2"] {
            seq += 1;
            db.append(
                "s",
                &Event {
                    seq,
                    change: Change::Queued {
                        id: id.into(),
                        agent: None,
                        prompt: format!("question {id}"),
                        max_requests: None,
                        steering: false,
                    },
                },
            )
            .await
            .unwrap();
        }
        let context = db.model_context("s", "q1", false).await.unwrap();
        let prompts: Vec<_> = context
            .turns
            .iter()
            .map(|turn| turn.prompt.as_str())
            .collect();
        assert_eq!(prompts, vec!["question a", "question b"]);
        let through = db.model_context("s", "q1", true).await.unwrap();
        assert_eq!(
            through.turns.len(),
            2,
            "queued current turn is not sent as history"
        );

        // Returning to the old branch must not include the other branch's
        // queued turns either.
        let (tree_seq, _, _) = db.tree("s".into()).await.unwrap();
        db.navigate("s".into(), tree_seq, "c:a".into())
            .await
            .unwrap();
        let mut seq = db.load("s").await.unwrap().seq;
        seq += 1;
        db.append(
            "s",
            &Event {
                seq,
                change: Change::Queued {
                    id: "q3".into(),
                    agent: None,
                    prompt: "question q3".into(),
                    max_requests: None,
                    steering: false,
                },
            },
        )
        .await
        .unwrap();
        let context = db.model_context("s", "q3", false).await.unwrap();
        let prompts: Vec<_> = context
            .turns
            .iter()
            .map(|turn| turn.prompt.as_str())
            .collect();
        assert_eq!(prompts, vec!["question a", "question b", "question c"]);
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

    #[tokio::test]
    async fn model_context_keeps_started_cancelled_and_interrupted_turns_and_skips_unstarted() {
        let db = Store::open(":memory:".into()).await.unwrap();
        init(&db, "s").await;
        let mut seq = 0u64;
        let mut next = |change: Change| {
            seq += 1;
            Event { seq, change }
        };
        let prod = crate::store::execution::Producer {
            provider: "test".into(),
            protocol: crate::provider::Protocol::Completion,
            model: "demo".into(),
        };

        // 1. Queued then cancelled before running (no execution, no output, no tools) -> excluded.
        db.append(
            "s",
            &next(Change::Queued {
                id: "q-cancel".into(),
                agent: None,
                prompt: "never started".into(),
                max_requests: None,
                steering: false,
            }),
        )
        .await
        .unwrap();
        db.append(
            "s",
            &next(Change::Finished {
                id: "q-cancel".into(),
                status: Status::Cancelled,
                error: None,
                stats: None,
            }),
        )
        .await
        .unwrap();

        // 2. Started then cancelled with saved TurnExecution -> included!
        db.append(
            "s",
            &next(Change::Queued {
                id: "run-cancel".into(),
                agent: None,
                prompt: "first request".into(),
                max_requests: None,
                steering: false,
            }),
        )
        .await
        .unwrap();
        db.append(
            "s",
            &next(Change::Started {
                id: "run-cancel".into(),
            }),
        )
        .await
        .unwrap();
        db.append_turn(
            "s",
            &next(Change::Finished {
                id: "run-cancel".into(),
                status: Status::Cancelled,
                error: None,
                stats: None,
            }),
            Vec::new(),
            Some(crate::store::execution::TurnExecution::new(
                prod.clone(),
                "first request".into(),
            )),
        )
        .await
        .unwrap();

        // 3. Started then interrupted with saved TurnExecution -> included!
        db.append(
            "s",
            &next(Change::Queued {
                id: "run-int".into(),
                agent: None,
                prompt: "second request".into(),
                max_requests: None,
                steering: false,
            }),
        )
        .await
        .unwrap();
        db.append(
            "s",
            &next(Change::Started {
                id: "run-int".into(),
            }),
        )
        .await
        .unwrap();
        db.append_turn(
            "s",
            &next(Change::Finished {
                id: "run-int".into(),
                status: Status::Interrupted,
                error: Some("Connection to model provider was interrupted".into()),
                stats: None,
            }),
            Vec::new(),
            Some(crate::store::execution::TurnExecution::new(
                prod,
                "second request".into(),
            )),
        )
        .await
        .unwrap();

        // 4. Follow-up "continue" turn sees both started turns in linear history.
        db.append(
            "s",
            &next(Change::Queued {
                id: "follow".into(),
                agent: None,
                prompt: "continue".into(),
                max_requests: None,
                steering: false,
            }),
        )
        .await
        .unwrap();
        let linear = db.model_context("s", "follow", false).await.unwrap();
        let ids: Vec<_> = linear.turns.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["run-cancel", "run-int"]);
        let execs = db.turn_executions("s", &linear.turns).await.unwrap();
        assert!(execs.contains_key("run-cancel"));
        assert!(execs.contains_key("run-int"));

        // Branched history preserves the exact same filtering.
        let (tree_seq, _, _) = db.tree("s".into()).await.unwrap();
        db.navigate("s".into(), tree_seq, "run-int:a".into())
            .await
            .unwrap();
        let mut seq = db.load("s").await.unwrap().seq;
        seq += 1;
        db.append(
            "s",
            &Event {
                seq,
                change: Change::Queued {
                    id: "branch-follow".into(),
                    agent: None,
                    prompt: "continue on branch".into(),
                    max_requests: None,
                    steering: false,
                },
            },
        )
        .await
        .unwrap();
        let branched = db.model_context("s", "branch-follow", false).await.unwrap();
        let branch_ids: Vec<_> = branched.turns.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(branch_ids, vec!["run-cancel", "run-int"]);
    }
}
