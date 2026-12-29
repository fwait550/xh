//! Durable summaries keyed by the exact immutable branch cutoff node.
use super::{Store, read_turn, tree};
use crate::compaction::{BranchContext, ModelContext, SummaryRecord, replayable};
use crate::protocol::{CompactionKind, CompactionMarker, Status};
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
);
CREATE TABLE IF NOT EXISTS compaction_usage (
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    head TEXT NOT NULL,
    after_tokens INTEGER NOT NULL,
    PRIMARY KEY(session,head)
);
CREATE TABLE IF NOT EXISTS compaction_markers (
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    id TEXT NOT NULL, cutoff TEXT NOT NULL, kind TEXT NOT NULL,
    covered_turns INTEGER, covered_steps INTEGER,
    before_tokens INTEGER, after_tokens INTEGER,
    checkpoint TEXT,
    PRIMARY KEY(session,id)
);
CREATE INDEX IF NOT EXISTS compaction_marker_cutoff ON compaction_markers(session,cutoff);";

// Old saves only retained the latest checkpoint within each execution. Never
// guess the trigger or token count when migrating a pre-existing summary.
pub(super) const IMPORT_MARKERS: &str = "
INSERT INTO compaction_markers(session,id,cutoff,kind,covered_turns)
SELECT session,lower(hex(randomblob(16))),cutoff,'legacy',covered_turns FROM compactions;
INSERT INTO compaction_markers(session,id,cutoff,kind,covered_steps,checkpoint)
SELECT session,lower(hex(randomblob(16))),turn||':a','rolling',
       json_extract(payload,'$.checkpoint.covered_steps')-1,json_extract(payload,'$.checkpoint.summary')
FROM turn_executions WHERE instr(payload,'\"checkpoint\":')>0 AND json_valid(payload)
  AND json_type(payload,'$.checkpoint.summary')='text';";

// A tool-boundary cursor (t0, b0, ...) is not the full assistant node. Walk
// only IDs, never turn payloads. Both the list and expansion use this filter.
const ACTIVE: &str = "WITH RECURSIVE path(node) AS (
    SELECT node FROM heads WHERE session=?1
    UNION
    SELECT p.node FROM path JOIN parents p ON p.session=?1
        AND p.id=substr(path.node,1,instr(path.node,':')-1) WHERE path.node<>''
) ";
const VISIBLE: &str = "m.session=?1 AND (NOT EXISTS(SELECT 1 FROM heads WHERE session=?1)
    OR m.cutoff IN (SELECT node FROM path))";

pub(super) fn save_marker(
    db: &rusqlite::Connection,
    session: &str,
    cutoff: &str,
    marker: &CompactionMarker,
    checkpoint: Option<&str>,
) -> Result<()> {
    let kind = match marker.kind {
        CompactionKind::Manual => "manual",
        CompactionKind::Auto => "auto",
        CompactionKind::Rolling => "rolling",
        CompactionKind::Legacy => "legacy",
    };
    // Session summaries already live in compactions. Rolling checkpoints would
    // otherwise be overwritten by the next checkpoint in the same turn.
    if checkpoint.is_none() {
        db.execute(
            "DELETE FROM compaction_markers WHERE session=? AND cutoff=? AND checkpoint IS NULL",
            params![session, cutoff],
        )?;
    }
    db.execute(
        "INSERT INTO compaction_markers(session,id,cutoff,kind,covered_turns,covered_steps,
          before_tokens,after_tokens,checkpoint) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            session,
            marker.id,
            cutoff,
            kind,
            marker.covered_turns,
            marker.covered_steps,
            marker.before_tokens,
            marker.after_tokens,
            checkpoint
        ],
    )?;
    Ok(())
}

impl Store {
    /// Load the complete branch (not just the 64-turn UI page) and select the
    /// longest stored summary whose exact cutoff node is still on that branch.
    pub(crate) async fn branch_context(&self, session: &str) -> Result<BranchContext> {
        let session = session.to_owned();
        self.read(move |db| branch_context(db, &session)).await
    }

    /// Main-model context for `current`: the effective summary plus the
    /// replayable suffix on this branch before `current` (or through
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

    /// A usage estimate belongs to one exact branch tip. Before the first
    /// navigation, linear sessions have no `heads` row.
    pub(crate) async fn compacted_usage(&self, session: &str) -> Result<Option<u64>> {
        let session = session.to_owned();
        self.read(move |db| {
            Ok(db
                .query_row(
                    "SELECT after_tokens FROM compaction_usage
                 WHERE session=?1 AND head=coalesce(
                     (SELECT node FROM heads WHERE session=?1),
                     (SELECT id||':a' FROM turns WHERE session=?1 ORDER BY ordinal DESC LIMIT 1)
                 )",
                    [session],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await
    }

    pub(crate) async fn compaction_markers(&self, session: &str) -> Result<Vec<CompactionMarker>> {
        let session = session.to_owned();
        self.read(move |db| {
            let sql = format!("{ACTIVE} SELECT m.id,m.cutoff,m.kind,m.covered_turns,m.covered_steps,m.before_tokens,m.after_tokens
                FROM compaction_markers m WHERE {VISIBLE} ORDER BY m.rowid DESC LIMIT ?2");
            let mut stmt = db.prepare_cached(&sql)?;
            let params = params![session, crate::protocol::MAX_COMPACTION_MARKERS];
            let markers = stmt.query_map(params, |row| {
                let node: String = row.get(1)?;
                Ok(CompactionMarker {
                    id: row.get(0)?,
                    turn: node.split_once(':').map_or(node.as_str(), |(turn, _)| turn).to_owned(),
                    kind: match row.get::<_, String>(2)?.as_str() {
                        "manual" => CompactionKind::Manual,
                        "auto" => CompactionKind::Auto,
                        "rolling" => CompactionKind::Rolling,
                        _ => CompactionKind::Legacy,
                    },
                    covered_turns: row.get(3)?,
                    covered_steps: row.get(4)?,
                    before_tokens: row.get(5)?,
                    after_tokens: row.get(6)?,
                })
            })?;
            let mut rows = markers.collect::<rusqlite::Result<Vec<_>>>()?;
            rows.reverse();
            Ok(rows)
        }).await
    }

    pub(crate) async fn compaction_summary(&self, session: &str, id: &str) -> Result<String> {
        let (session, id) = (session.to_owned(), id.to_owned());
        self.read(move |db| {
            let sql = format!(
                "{ACTIVE} SELECT coalesce(m.checkpoint,c.summary) FROM compaction_markers m
                LEFT JOIN compactions c ON c.session=m.session AND c.cutoff=m.cutoff
                WHERE {VISIBLE} AND m.id=?2"
            );
            db.query_row(&sql, params![session, id], |row| row.get(0))
                .optional()?
                .context("Summary unavailable on this branch")
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn save_summary(&self, session: &str, record: SummaryRecord) -> Result<()> {
        self.save_summary_with_usage(session, record, None).await
    }

    #[cfg(test)]
    async fn save_summary_with_usage(
        &self,
        session: &str,
        record: SummaryRecord,
        after_tokens: Option<u64>,
    ) -> Result<()> {
        self.persist_summary(session, record, false, None, after_tokens)
            .await
            .map(|_| ())
    }

    /// Atomically persist the summary and the estimate at the last finished
    /// node. Pending requests may already be queued after that node.
    pub(crate) async fn persist_summary(
        &self,
        session: &str,
        record: SummaryRecord,
        automatic: bool,
        before_tokens: Option<u64>,
        after_tokens: Option<u64>,
    ) -> Result<CompactionMarker> {
        let session = session.to_owned();
        self.run(move |db| {
            let tx = db.transaction()?;
            let branch = load_branch(&tx, &session)?;
            let index = branch.replayable_indices()
                .position(|i| branch.nodes[i] == record.cutoff)
                .context("branch changed during compaction; summary not saved")?;
            ensure!(
                !record.model.is_empty() && !record.summary.is_empty() && record.summary.trim() == record.summary,
                "invalid summary record"
            );
            ensure!(
                index + 1 == record.covered_turns,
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
            if let Some(tokens) = after_tokens {
                let head = branch.turns.iter().rposition(|turn| turn.status.is_finished())
                    .context("missing finished turn during compaction")?;
                tx.execute(
                    "INSERT OR REPLACE INTO compaction_usage(session,head,after_tokens) VALUES (?1,?2,?3)",
                    params![session, branch.nodes[head], tokens],
                )?;
            }
            let marker = CompactionMarker {
                id: crate::new_id(),
                turn: record.cutoff.split_once(':').context("invalid cutoff")?.0.to_owned(),
                kind: if automatic { CompactionKind::Auto } else { CompactionKind::Manual },
                covered_turns: Some(record.covered_turns),
                covered_steps: None,
                before_tokens,
                after_tokens,
            };
            save_marker(&tx, &session, &record.cutoff, &marker, None)?;
            tx.commit()?;
            Ok(marker)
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

fn load_branch(db: &rusqlite::Connection, session: &str) -> Result<BranchContext> {
    let (nodes, turns) = tree::branch(db, session)?.into_iter().unzip();
    let execution_bytes = db
        .prepare_cached("SELECT turn,octet_length(payload) FROM turn_executions WHERE session=?")?
        .query_map([session], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(BranchContext {
        turns,
        nodes,
        execution_bytes,
        ..Default::default()
    })
}

fn branch_context(db: &rusqlite::Connection, session: &str) -> Result<BranchContext> {
    let mut branch = load_branch(db, session)?;
    let mut stored = load_summaries(db, session)?;
    let cutoff = branch
        .replayable_indices()
        .rev()
        .find(|&i| stored.contains_key(&branch.nodes[i]));
    branch.summary = cutoff.and_then(|i| stored.remove(&branch.nodes[i]));
    // Bind exact node IDs in one query. A partial tool boundary must never
    // inherit a checkpoint from later in the turn, even after a branch switch.
    let suffix = &branch.nodes[cutoff.map_or(0, |i| i + 1)..];
    let mut stmt = db.prepare_cached(
        "SELECT cutoff, checkpoint FROM compaction_markers WHERE rowid IN (
            SELECT max(rowid) FROM compaction_markers WHERE session=?1 AND checkpoint IS NOT NULL
            AND cutoff IN (SELECT value FROM json_each(?2)) GROUP BY cutoff
         )",
    )?;
    branch.checkpoints = stmt
        .query_map(params![session, serde_json::to_string(suffix)?], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(branch)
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
    Ok(replayable(turn, false)
        || (matches!(turn.status, Status::Cancelled | Status::Interrupted)
            && has_turn_execution(db, session, &turn.id)?))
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
    let best = db.query_row(
        "SELECT t.ordinal,c.cutoff,c.summary,c.model,c.covered_turns
         FROM compactions c JOIN turns t ON t.session=c.session AND t.id=substr(c.cutoff,1,length(c.cutoff)-2)
         WHERE c.session=? AND substr(c.cutoff,-2)=':a'
           AND t.status IN ('completed','cancelled','interrupted') AND t.ordinal<=?
         ORDER BY t.ordinal DESC LIMIT 1",
        params![session, end],
        |row| Ok((row.get::<_, i64>(0)?, SummaryRecord {
            cutoff: row.get(1)?, summary: row.get(2)?, model: row.get(3)?, covered_turns: row.get(4)?,
        })),
    ).optional()?;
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
        let Plan::Ready(plan) = plan(&context, false, None, None) else {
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
        let marker = db.compaction_markers("s").await.unwrap().pop().unwrap();
        assert_eq!(marker.turn, "a");

        // Reopen the database: no in-memory state bridges the restart.
        drop(db);
        let db = Store::open(path).await.unwrap();
        assert_eq!(
            db.compaction_summary("s", &marker.id).await.unwrap(),
            "stored summary"
        );
        assert_eq!(db.compaction_markers("s").await.unwrap(), [marker]);
        let context = db.branch_context("s").await.unwrap();
        let summary = context.summary.as_ref().expect("summary should apply");
        assert_eq!(summary.summary, "stored summary");
        assert_eq!(summary.covered_turns, 1);
        assert_eq!(context.uncompressed_count(), 67);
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
        let Plan::Ready(plan) = plan(&context, false, None, None) else {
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
    async fn branch_reuses_an_earlier_summary_and_summarizes_only_the_visible_tool_prefix() {
        let db = Store::open(":memory:".into()).await.unwrap();
        init(&db, "s").await;
        let mut seq = 0;
        for id in ["a", "b", "c", "d", "e"] {
            add_turn(&db, "s", &mut seq, id, id == "c").await;
            if id == "d" {
                assert_eq!(save_planned(&db, "s").await.cutoff, "b:a");
            }
        }
        assert_eq!(save_planned(&db, "s").await.cutoff, "c:a");
        db.navigate("s".into(), seq, "c:t0".into()).await.unwrap();
        seq = db.load("s").await.unwrap().seq;
        for id in ["x", "y"] {
            add_turn(&db, "s", &mut seq, id, false).await;
        }
        let ctx = db.branch_context("s").await.unwrap();
        assert_eq!(ctx.summary.unwrap().cutoff, "b:a");
        let planned = save_planned(&db, "s").await;
        assert_eq!(planned.cutoff, "c:t0");
        let visible = db.compaction_markers("s").await.unwrap();
        assert_eq!(
            visible.iter().map(|m| m.turn.as_str()).collect::<Vec<_>>(),
            ["b", "c"]
        );
        let partial_id = &visible[1].id;
        assert_eq!(
            db.compaction_summary("s", partial_id).await.unwrap(),
            "stored summary"
        );
        assert_eq!(planned.previous_summary.as_deref(), Some("stored summary"));
        let text = planned.chunks.concat();
        assert!(text.contains("question c") && text.contains("read"));
        assert!(!text.contains("answer c") && !text.contains("question b"));
        let model = db.model_context("s", "y", true).await.unwrap();
        assert_eq!(model.summary.unwrap().cutoff, "c:t0");
        assert_eq!(
            model
                .turns
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["x", "y"]
        );
        db.navigate("s".into(), seq, "e:a".into()).await.unwrap();
        assert!(db.compaction_summary("s", partial_id).await.is_err());
        let restored = db.compaction_markers("s").await.unwrap();
        assert_eq!(restored.len(), 2);
        assert_ne!(&restored[1].id, partial_id);
        assert_eq!(
            db.branch_context("s")
                .await
                .unwrap()
                .summary
                .unwrap()
                .cutoff,
            "c:a"
        );
    }

    #[tokio::test]
    async fn compacted_usage_survives_restart_only_at_the_saved_branch_tip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let db = Store::open(path.clone()).await.unwrap();
        init(&db, "s").await;
        let mut seq = 0;
        for id in ["a", "b", "c"] {
            add_turn(&db, "s", &mut seq, id, id == "c").await;
        }
        let record = SummaryRecord {
            cutoff: "a:a".into(),
            summary: "first".into(),
            model: "test".into(),
            covered_turns: 1,
        };
        db.save_summary_with_usage("s", record.clone(), Some(240))
            .await
            .unwrap();
        db.save_summary_with_usage("s", record.clone(), Some(241))
            .await
            .unwrap();
        drop(db);
        let db = Store::open(path).await.unwrap();
        assert_eq!(db.compacted_usage("s").await.unwrap(), Some(241));
        let mut stale = record;
        stale.covered_turns = 2;
        assert!(
            db.save_summary_with_usage("s", stale, Some(10))
                .await
                .is_err()
        );
        assert_eq!(db.compacted_usage("s").await.unwrap(), Some(241));
        for (node, expected) in [("c:t0", None), ("b:a", None), ("c:a", Some(241))] {
            let (seq, _, _) = db.tree("s".into()).await.unwrap();
            db.navigate("s".into(), seq, node.into()).await.unwrap();
            assert_eq!(db.compacted_usage("s").await.unwrap(), expected);
        }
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
        let mut execution =
            crate::store::execution::TurnExecution::new(prod.clone(), "first request".into());
        execution.push_user("replay".repeat(20_000), 0, None);
        db.append_turn(
            "s",
            &next(Change::Finished {
                id: "run-cancel".into(),
                status: Status::Cancelled,
                error: None,
                stats: None,
            }),
            Vec::new(),
            Some(execution),
            None,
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
            None,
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

        let context = db.branch_context("s").await.unwrap();
        assert_eq!(context.uncompressed_count(), 2);
        assert_eq!(context.last_replayable_id(), Some("run-int"));
        assert!(context.urgent());
        assert!(context.retained_tokens(None, 2) >= 30_000);
        assert!(context.retained_tokens(None, 1) < 1000);
        let Plan::Ready(first) = plan(&context, true, Some(90), Some(100)) else {
            panic!("expected execution-only plan")
        };
        assert_eq!(first.cutoff, "run-cancel:a");
        assert_eq!((first.covered_turns, first.retained), (1, 1));
        assert!(first.chunks.concat().contains("first request"));
        assert!(!first.chunks.concat().contains("never started"));
        let mut record = SummaryRecord {
            cutoff: "q-cancel:a".into(),
            summary: "work so far".into(),
            model: "model".into(),
            covered_turns: first.covered_turns,
        };
        assert!(db.save_summary("s", record.clone()).await.is_err());
        record.cutoff = first.cutoff;
        db.save_summary_with_usage("s", record.clone(), Some(321))
            .await
            .unwrap();
        let after = db.model_context("s", "follow", false).await.unwrap();
        assert_eq!(after.summary, Some(record.clone()));
        assert_eq!(after.turns, linear.turns[1..]);
        assert_eq!(db.turn_executions("s", &linear.turns).await.unwrap(), execs);
        // The pending request is not associated with the saved estimate.
        assert_eq!(db.compacted_usage("s").await.unwrap(), None);

        // Branched history preserves the exact same filtering and cutoff.
        let (tree_seq, _, _) = db.tree("s".into()).await.unwrap();
        db.navigate("s".into(), tree_seq, "run-int:a".into())
            .await
            .unwrap();
        assert_eq!(db.compacted_usage("s").await.unwrap(), Some(321));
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
        assert_eq!(branched.summary, Some(record.clone()));
        assert_eq!(branched.turns, after.turns);
        assert_eq!(db.compacted_usage("s").await.unwrap(), None);
        let branch = db.branch_context("s").await.unwrap();
        assert_eq!(branch.uncompressed_count(), 1);
        assert!(!branch.urgent());
        let Plan::Ready(last) = plan(&branch, false, Some(80), Some(100)) else {
            panic!("expected interrupted cutoff")
        };
        assert_eq!(last.cutoff, "run-int:a");
        assert_eq!((last.covered_turns, last.retained), (2, 0));
        assert_eq!(last.previous_summary.as_deref(), Some("work so far"));
        assert!(last.chunks.concat().contains("second request"));
        assert!(!last.chunks.concat().contains("first request"));
        record.cutoff = last.cutoff;
        record.covered_turns = last.covered_turns;
        db.save_summary("s", record.clone()).await.unwrap();
        let final_context = db.model_context("s", "branch-follow", false).await.unwrap();
        assert_eq!(final_context.summary, Some(record));
        assert!(final_context.turns.is_empty());
        let final_branch = db.branch_context("s").await.unwrap();
        assert_eq!(final_branch.uncompressed_count(), 0);
        assert!(matches!(
            plan(&final_branch, true, Some(95), Some(100)),
            Plan::AlreadyCompacted
        ));
    }
}
