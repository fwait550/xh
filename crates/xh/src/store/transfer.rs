//! Portable, text-only session transfer.
//!
//! An archive contains completed visible branch text only. Local settings,
//! credentials, image payloads, tool calls, guidance, events, errors, model
//! stats, compactions and subagent state are deliberately not transferable.
//! Importing never replays an action: it creates a new saved session from the
//! caller's already validated settings and inserts completed text turns.
use super::{Store, save_draft, stage, tree};
use crate::protocol::{NewSession, Request, Status, validate_id, validate_prompt};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const FORMAT: &str = "xh-session";
const VERSION: u32 = 1;
const MAX_ARCHIVE_BYTES: usize = 2 * 1024 * 1024;
// Keep many short turns exportable, including history beyond the UI page,
// while bounding the amount of SQLite work a tiny archive can request.
const MAX_TURNS: usize = 4096;
// The agent caps a completed response at the same size.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Serialize)]
struct ArchiveOut {
    format: &'static str,
    version: u32,
    source: String,
    turns: Vec<TurnOut>,
}

#[derive(Serialize)]
struct TurnOut {
    prompt: String,
    output: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveIn {
    format: String,
    version: u32,
    source: String,
    turns: Vec<TurnIn>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnIn {
    prompt: String,
    output: String,
}

impl Store {
    /// Export the active branch's completed, non-empty text history.
    ///
    /// The read happens in one transaction. A saved session with any queued or
    /// running turn is not a stable source and is rejected rather than racing
    /// an in-progress response. The result has no local paths, routes, model
    /// choices, credentials, images, events or tool details.
    pub(crate) async fn export_session(&self, session: &str) -> Result<Value> {
        validate_id(session)?;
        let session = session.to_owned();
        self.run(move |db| {
            let tx = db.transaction()?;
            let saved: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [&session],
                |row| row.get(0),
            )?;
            ensure!(saved, "session not found");
            let draft: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM temp.drafts WHERE id=?1)",
                [&session],
                |row| row.get(0),
            )?;
            ensure!(!draft, "cannot export a session with an unsaved draft");
            let busy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM turns
                 WHERE session=?1 AND status IN ('queued','running'))",
                [&session],
                |row| row.get(0),
            )?;
            ensure!(!busy, "session has running or queued work");

            let branch = tree::branch(&tx, &session)?;
            ensure!(
                branch.len() <= MAX_TURNS,
                "session has too many turns to export (limit {MAX_TURNS})"
            );
            let mut turns = Vec::new();
            for (_, turn) in branch {
                if turn.status != Status::Completed {
                    continue;
                }
                // A branch cut through a turn is visible history, but the
                // projected turn's output is still the only text exported;
                // its boundary and tool data are not serialized.
                if turn.output.trim().is_empty() {
                    continue;
                }
                validate_prompt(&turn.prompt).context("invalid prompt in source session")?;
                ensure!(
                    turn.output.len() <= MAX_RESPONSE_BYTES,
                    "response in source session exceeds {MAX_RESPONSE_BYTES} bytes"
                );
                ensure!(
                    turns.len() < MAX_TURNS,
                    "session has too many turns to export (limit {MAX_TURNS})"
                );
                turns.push(TurnOut {
                    prompt: turn.prompt,
                    output: turn.output,
                });
            }
            ensure!(!turns.is_empty(), "session has no completed text history");
            let archive = ArchiveOut {
                format: FORMAT,
                version: VERSION,
                source: session.clone(),
                turns,
            };
            let value = serde_json::to_value(&archive).context("cannot encode session archive")?;
            let bytes = serde_json::to_vec(&value).context("cannot measure session archive")?;
            ensure!(
                bytes.len() <= MAX_ARCHIVE_BYTES,
                "session archive exceeds {MAX_ARCHIVE_BYTES} bytes"
            );
            tx.commit()?;
            Ok(value)
        })
        .await
    }

    /// Import an archive as a brand-new saved session.
    ///
    /// `init` is the trusted local setup supplied by the request (new session
    /// ID, title, workspace, directory and provider route/choice). The archive
    /// supplies only bounded, validated completed prompt/response text. All
    /// validation occurs before opening the write transaction, and the whole
    /// session creation is one transaction so any error leaves no partial row.
    pub(crate) async fn import_session(&self, data: Value, init: NewSession) -> Result<()> {
        // Reuse the protocol's checks for the caller-supplied setup. Import
        // never reads a workspace, route or directory from the archive.
        Request::Import {
            init: init.clone(),
            data: Value::Null,
        }
        .validate()?;

        let bytes = serde_json::to_vec(&data).context("cannot measure session archive")?;
        ensure!(
            bytes.len() <= MAX_ARCHIVE_BYTES,
            "session archive exceeds {MAX_ARCHIVE_BYTES} bytes"
        );
        let archive: ArchiveIn =
            serde_json::from_value(data).context("invalid session archive format")?;
        ensure!(
            archive.format == FORMAT,
            "unsupported session archive format"
        );
        ensure!(
            archive.version == VERSION,
            "unsupported session archive version"
        );
        validate_id(&archive.source).context("invalid source session ID")?;
        ensure!(
            (1..=MAX_TURNS).contains(&archive.turns.len()),
            "session archive must contain 1 to {MAX_TURNS} turns"
        );
        for turn in &archive.turns {
            validate_prompt(&turn.prompt).context("invalid prompt in session archive")?;
            ensure!(
                !turn.output.trim().is_empty(),
                "response in session archive cannot be empty"
            );
            ensure!(
                turn.output.len() <= MAX_RESPONSE_BYTES,
                "response in session archive exceeds {MAX_RESPONSE_BYTES} bytes"
            );
        }

        let session = init.session.clone();
        self.run(move |db| {
            let tx = db.transaction()?;
            let exists: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sessions WHERE id=?1
                    UNION ALL
                    SELECT 1 FROM temp.drafts WHERE id=?1
                 )",
                [&session],
                |row| row.get(0),
            )?;
            ensure!(!exists, "session ID already exists");
            // `stage` and `save_draft` use the exact same setup path as a new
            // interactive session, including the local settings tables.
            ensure!(stage(&tx, &init)?, "session ID already exists");
            save_draft(&tx, &session)?;
            let turn_count = archive.turns.len() as i64;
            for (ordinal, turn) in archive.turns.into_iter().enumerate() {
                tx.execute(
                    "INSERT INTO turns(
                        session,id,ordinal,prompt,output,status,error,choice,tools,
                        guidance,context_tokens,max_requests,stats
                     ) VALUES(
                        ?1,?2,?3,?4,?5,'completed',NULL,NULL,'[]','[]',
                        NULL,NULL,NULL
                     )",
                    params![
                        &session,
                        format!("import-{}", ordinal + 1),
                        (ordinal + 1) as i64,
                        &turn.prompt,
                        &turn.output,
                    ],
                )
                .context("cannot store imported turn")?;
            }
            // Event sequence numbers double as turn ordinals. Resume above
            // the imported turns so the next queued turn cannot collide with
            // one of them and replay continues from the snapshot sequence.
            tx.execute(
                "UPDATE sessions SET seq=?2 WHERE id=?1",
                params![&session, turn_count],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Change, Event, NewSession, Status};
    use serde_json::{Value, json};
    use std::path::PathBuf;

    async fn store() -> Store {
        Store::open(PathBuf::from(":memory:")).await.unwrap()
    }

    async fn add_session(store: &Store, id: &str, title: &str) {
        store.create(id, title, None, None, None).await.unwrap();
    }

    async fn add_turn(
        store: &Store,
        session: &str,
        id: &str,
        ordinal: i64,
        prompt: &str,
        output: &str,
        status: &str,
    ) {
        let (session, id, prompt, output, status) = (
            session.to_owned(),
            id.to_owned(),
            prompt.to_owned(),
            output.to_owned(),
            status.to_owned(),
        );
        store
            .run(move |db| {
                db.execute(
                    "INSERT INTO turns(
                        session,id,ordinal,prompt,output,status,error,choice,tools,
                        guidance,context_tokens,max_requests,stats
                     ) VALUES(
                        ?1,?2,?3,?4,?5,?6,NULL,NULL,'[]','[]',
                        NULL,NULL,NULL
                     )",
                    params![session, id, ordinal, prompt, output, status],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    fn init(id: &str, title: &str) -> NewSession {
        NewSession {
            session: id.to_owned(),
            title: title.to_owned(),
            route: None,
            workspace: None,
            directory: None,
            choice: None,
        }
    }

    async fn count(store: &Store, table: &str, session: &str) -> i64 {
        let table = table.to_owned();
        let session = session.to_owned();
        store
            .run(move |db| {
                Ok(db.query_row(
                    &format!("SELECT count(*) FROM {table} WHERE session=?1"),
                    [session],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn round_trip_preserves_text_and_never_exports_local_state() {
        let store = store().await;
        add_session(&store, "source", "PRIVATE TITLE").await;
        add_turn(
            &store,
            "source",
            "t1",
            0,
            "first question",
            "first answer",
            "completed",
        )
        .await;
        add_turn(
            &store,
            "source",
            "t2",
            1,
            "second question",
            "second answer",
            "completed",
        )
        .await;
        // Incomplete turns are not exportable, and a cancelled turn is not
        // completed text.
        add_turn(&store, "source", "t3", 2, "not finished", "", "cancelled").await;

        let archive = store.export_session("source").await.unwrap();
        assert_eq!(
            archive,
            json!({
                "format": "xh-session",
                "version": 1,
                "source": "source",
                "turns": [
                    {"prompt": "first question", "output": "first answer"},
                    {"prompt": "second question", "output": "second answer"}
                ]
            })
        );
        let encoded = serde_json::to_string(&archive).unwrap();
        assert!(!encoded.contains("PRIVATE TITLE"));
        assert!(!encoded.contains("route"));
        assert!(!encoded.contains("workspace"));

        store
            .import_session(archive.clone(), init("imported", "Local title"))
            .await
            .unwrap();

        let imported = store.export_session("imported").await.unwrap();
        assert_eq!(imported["turns"], archive["turns"]);
        assert_eq!(imported["source"], "imported");
        assert_eq!(count(&store, "turns", "imported").await, 2);
        assert_eq!(count(&store, "events", "imported").await, 0);
        assert_eq!(count(&store, "turn_images", "imported").await, 0);
        assert_eq!(count(&store, "turn_image_digests", "imported").await, 0);
        assert_eq!(count(&store, "pending_images", "imported").await, 0);
        assert_eq!(count(&store, "compactions", "imported").await, 0);

        // The imported rows have no replayed tool calls, guidance, stats or
        // errors, and every turn is completed.
        store
            .run(move |db| {
                let mut stmt = db.prepare(
                    "SELECT status,error,choice,tools,guidance,context_tokens,
                            max_requests,stats
                     FROM turns WHERE session='imported' ORDER BY ordinal",
                )?;
                let mut rows = stmt.query([])?;
                let mut found = 0;
                while let Some(row) = rows.next()? {
                    found += 1;
                    assert_eq!(row.get::<_, String>(0)?, "completed");
                    assert_eq!(row.get::<_, Option<String>>(1)?, None);
                    assert_eq!(row.get::<_, Option<String>>(2)?, None);
                    assert_eq!(row.get::<_, String>(3)?, "[]");
                    assert_eq!(row.get::<_, String>(4)?, "[]");
                    assert_eq!(row.get::<_, Option<i64>>(5)?, None);
                    assert_eq!(row.get::<_, Option<i64>>(6)?, None);
                    assert_eq!(row.get::<_, Option<String>>(7)?, None);
                }
                assert_eq!(found, 2);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn imported_history_is_used_by_the_next_model_request() {
        let store = store().await;
        add_session(&store, "source", "source").await;
        add_turn(
            &store,
            "source",
            "t1",
            1,
            "remember alpha",
            "alpha acknowledged",
            "completed",
        )
        .await;
        add_turn(&store, "source", "t2", 2, "", "", "cancelled").await;
        let archive = store.export_session("source").await.unwrap();
        store
            .import_session(archive, init("dest", "dest"))
            .await
            .unwrap();
        store
            .append(
                "dest",
                &Event {
                    seq: 2,
                    change: Change::Queued {
                        id: "current".into(),
                        prompt: "next".into(),
                        max_requests: None,
                        steering: false,
                    },
                },
            )
            .await
            .unwrap();

        let context = store.model_context("dest", "current", false).await.unwrap();
        assert_eq!(context.turns.len(), 1);
        assert_eq!(context.turns[0].prompt, "remember alpha");
        assert_eq!(context.turns[0].output, "alpha acknowledged");
        assert_eq!(context.turns[0].status, Status::Completed);
        assert!(context.turns[0].tools.is_empty());
        assert!(context.turns[0].guidance.is_empty());
    }

    #[tokio::test]
    async fn active_branch_only_round_trips_and_is_visible_to_the_model() {
        let store = store().await;
        add_session(&store, "branched", "branched").await;
        add_turn(
            &store,
            "branched",
            "t1",
            1,
            "shared Q",
            "shared A",
            "completed",
        )
        .await;
        add_turn(
            &store,
            "branched",
            "t2",
            2,
            "active Q",
            "active A",
            "completed",
        )
        .await;
        add_turn(
            &store,
            "branched",
            "t3",
            3,
            "inactive Q",
            "inactive A",
            "completed",
        )
        .await;
        store
            .run(|db| {
                db.execute_batch(
                    "INSERT INTO parents(session,id,node) VALUES
                        ('branched','t1',''),
                        ('branched','t2','t1:a'),
                        ('branched','t3','t1:a');
                     INSERT INTO heads(session,node) VALUES('branched','t2:a');",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let archive = store.export_session("branched").await.unwrap();
        assert_eq!(
            archive["turns"],
            json!([
                {"prompt": "shared Q", "output": "shared A"},
                {"prompt": "active Q", "output": "active A"}
            ])
        );
        store
            .import_session(archive, init("branch-dest", "branch-dest"))
            .await
            .unwrap();
        let imported = store.export_session("branch-dest").await.unwrap();
        assert_eq!(
            imported["turns"],
            json!([
                {"prompt": "shared Q", "output": "shared A"},
                {"prompt": "active Q", "output": "active A"}
            ])
        );

        store
            .append(
                "branch-dest",
                &Event {
                    seq: 3,
                    change: Change::Queued {
                        id: "next".into(),
                        prompt: "next Q".into(),
                        max_requests: None,
                        steering: false,
                    },
                },
            )
            .await
            .unwrap();
        let context = store
            .model_context("branch-dest", "next", false)
            .await
            .unwrap();
        let prompts: Vec<_> = context.turns.iter().map(|t| t.prompt.as_str()).collect();
        assert_eq!(prompts, ["shared Q", "active Q"]);
        assert!(context.turns.iter().all(|t| t.status == Status::Completed));
    }

    #[tokio::test]
    async fn export_rejects_drafts_missing_and_live_sessions() {
        let store = store().await;
        assert!(store.export_session("missing").await.is_err());

        add_session(&store, "live", "live").await;
        add_turn(&store, "live", "t1", 0, "p", "o", "completed").await;
        add_turn(&store, "live", "t2", 1, "p", "", "queued").await;
        assert!(store.export_session("live").await.is_err());
        add_turn(&store, "live", "t3", 2, "p", "o", "completed").await;
        add_turn(&store, "live", "t4", 3, "p", "", "running").await;
        assert!(store.export_session("live").await.is_err());

        add_session(&store, "empty", "empty").await;
        assert!(store.export_session("empty").await.is_err());
    }

    fn generated_archive(extra_turns: usize, output_bytes: usize) -> Value {
        let mut turns = Vec::new();
        for i in 0..extra_turns {
            turns.push(json!({"prompt": format!("p{i}"), "output": format!("o{i}")}));
        }
        turns.push(json!({"prompt": "last", "output": "x".repeat(output_bytes)}));
        json!({
            "format": "xh-session",
            "version": 1,
            "source": "portable",
            "turns": turns,
        })
    }

    #[tokio::test]
    async fn import_validates_format_bounds_and_fields_without_creating_session() {
        let store = store().await;

        let bad_values = [
            json!(null),
            json!({}),
            json!({"format":"other","version":1,"source":"s","turns":[]}),
            json!({"format":"xh-session","version":2,"source":"s","turns":[]}),
            json!({"format":"xh-session","version":1,"source":"../bad","turns":[]}),
            json!({"format":"xh-session","version":1,"source":"s","turns":[],"extra":true}),
            json!({"format":"xh-session","version":1,"source":"s","turns":[]}),
            json!({"format":"xh-session","version":1,"source":"s","turns":[{"prompt":"","output":"o"}]}),
            json!({"format":"xh-session","version":1,"source":"s","turns":[{"prompt":"p","output":""}]}),
            json!({"format":"xh-session","version":1,"source":"s","turns":[{"prompt":"p","output":"o","tools":[]}]}),
            json!({"format":"xh-session","version":1,"source":"s","turns":[{"prompt":"x".repeat(crate::protocol::MAX_PROMPT_BYTES + 1),"output":"o"}]}),
            json!({"format":"xh-session","version":1,"source":"s","turns":[{"prompt":"p","output":"x".repeat(64 * 1024 + 1)}]}),
        ];
        for (i, data) in bad_values.into_iter().enumerate() {
            assert!(
                store
                    .import_session(data, init(&format!("bad{i}"), "title"))
                    .await
                    .is_err(),
                "bad archive {i} was accepted"
            );
            assert!(store.export_session(&format!("bad{i}")).await.is_err());
        }

        // Exceeds the whole-archive cap even though each response is valid.
        let too_big = generated_archive(0, 2 * 1024 * 1024);
        assert!(
            store
                .import_session(too_big, init("too-big", "title"))
                .await
                .is_err()
        );
        assert!(store.export_session("too-big").await.is_err());

        // More than the bounded turn count.
        let too_many = generated_archive(MAX_TURNS, 1);
        assert!(
            store
                .import_session(too_many, init("too-many", "title"))
                .await
                .is_err()
        );
        assert!(store.export_session("too-many").await.is_err());

        // At the byte-size boundary the archive remains importable.
        let archive = generated_archive(0, 64 * 1024);
        assert!(serde_json::to_vec(&archive).unwrap().len() < MAX_ARCHIVE_BYTES);
        store
            .import_session(archive, init("boundary", "title"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn import_collision_and_mid_transaction_failure_leave_no_partial_state() {
        let store = store().await;
        add_session(&store, "existing", "keep").await;
        add_turn(
            &store,
            "existing",
            "old",
            0,
            "old prompt",
            "old output",
            "completed",
        )
        .await;
        let archive = generated_archive(1, 2);

        assert!(
            store
                .import_session(archive.clone(), init("existing", "replace"))
                .await
                .is_err()
        );
        assert_eq!(count(&store, "turns", "existing").await, 1);
        assert_eq!(
            store.export_session("existing").await.unwrap()["turns"][0]["prompt"],
            "old prompt"
        );

        // Simulate a failure while inserting a later turn: the session row and
        // earlier imported turns must be rolled back together.
        let session = "rollback".to_owned();
        store
            .run(move |db| {
                db.execute_batch(
                    "CREATE TEMP TRIGGER fail_import BEFORE INSERT ON turns
                     WHEN NEW.session='rollback' AND NEW.ordinal=1
                     BEGIN SELECT RAISE(ABORT, 'forced import failure'); END;",
                )?;
                let _ = session;
                Ok(())
            })
            .await
            .unwrap();
        assert!(
            store
                .import_session(archive.clone(), init("rollback", "rollback"))
                .await
                .is_err()
        );
        assert!(store.export_session("rollback").await.is_err());
        let leftovers: bool = store
            .run(|db| {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE id='rollback')
                         OR EXISTS(SELECT 1 FROM turns WHERE session='rollback')
                         OR EXISTS(SELECT 1 FROM session_routes WHERE session='rollback')",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert!(!leftovers);

        // A fresh, non-colliding ID still works after the rollback.
        store
            .import_session(archive, init("fresh", "fresh"))
            .await
            .unwrap();
        assert_eq!(count(&store, "turns", "fresh").await, 2);
    }
}
