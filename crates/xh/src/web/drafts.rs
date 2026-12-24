use super::auth::Device;
use crate::store::Store;
use anyhow::{Result, ensure};
use rusqlite::{TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub(super) struct Draft {
    pub session: String,
    text: String,
    revision: u64,
}

#[cfg(test)]
pub(crate) async fn clear(store: &Store, session: &str) {
    let session = session.to_owned();
    let _ = store
        .run(move |db| {
            db.execute("DELETE FROM web_drafts WHERE session=?1", [session])?;
            Ok(())
        })
        .await;
}

pub(crate) async fn terminal(
    store: &Store,
    session: String,
    text: Option<String>,
) -> Result<Value> {
    let device = Device {
        id: "tui".into(),
        name: "Terminal".into(),
        view: false,
    };
    let draft = text.map(|text| Draft {
        session: session.clone(),
        text,
        revision: 0,
    });
    access(store, device, session, draft).await
}

pub(super) async fn access(
    store: &Store,
    device: Device,
    session: String,
    draft: Option<Draft>,
) -> Result<Value> {
    crate::protocol::validate_id(&session)?;
    if let Some(d) = draft {
        ensure!(
            d.text.len() <= crate::protocol::MAX_PROMPT_BYTES,
            "draft too large"
        );
        store
            .run(move |db| {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute(
                    "DELETE FROM web_drafts WHERE updated < unixepoch()-2592000",
                    [],
                )?;
                let revision: u64 = tx.query_row(
                    "SELECT coalesce(max(revision),0) FROM web_drafts WHERE session=?1 AND device=?2",
                    params![session, device.id],
                    |row| row.get(0),
                )?;
                ensure!(
                    device.id == "tui" || revision == d.revision,
                    "Draft changed in another tab. Reload before saving again."
                );
                tx.execute(
                    "INSERT OR REPLACE INTO web_drafts(session,device,name,body,revision,updated)
                     VALUES(?1,?2,?3,?4,?5,unixepoch())",
                    params![session, device.id, device.name, d.text, revision + 1],
                )?;
                tx.commit()?;
                Ok(json!({"revision": revision + 1}))
            })
            .await
    } else {
        store
            .read(move |db| {
                let rows = db
                    .prepare(
                        "SELECT device,name,body,revision FROM web_drafts
                         WHERE session=?1 AND (device=?2 OR body!='')
                           AND updated >= unixepoch()-2592000
                         ORDER BY updated DESC LIMIT 64",
                    )?
                    .query_map(params![session, device.id], |r| {
                        Ok(json!({
                            "device": r.get::<_, String>(0)?,
                            "name": r.get::<_, String>(1)?,
                            "text": r.get::<_, String>(2)?,
                            "revision": r.get::<_, u64>(3)?
                        }))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(json!({"drafts": rows}))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn restore_across_devices_reject_stale_tab_and_forget_deleted_session() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().join("sessions.sqlite3"))
            .await
            .unwrap();
        let device = |id: &str| Device {
            id: id.into(),
            name: id.into(),
            view: false,
        };
        let draft = || {
            Some(Draft {
                session: "s".into(),
                text: "hello".into(),
                revision: 0,
            })
        };
        let edit = || access(&store, device("phone"), "s".into(), draft());
        let read = || access(&store, device("laptop"), "s".into(), None);
        assert_eq!(edit().await.unwrap()["revision"], 1);
        assert!(edit().await.is_err());
        assert_eq!(read().await.unwrap()["drafts"][0]["text"], "hello");
        clear(&store, "s").await;
        assert_eq!(read().await.unwrap()["drafts"], json!([]));

        let max_ok = Draft {
            session: "s2".into(),
            text: "x".repeat(crate::protocol::MAX_PROMPT_BYTES),
            revision: 0,
        };
        assert_eq!(
            access(&store, device("web"), "s2".into(), Some(max_ok))
                .await
                .unwrap()["revision"],
            1
        );
        let too_large = Draft {
            session: "s2".into(),
            text: "x".repeat(crate::protocol::MAX_PROMPT_BYTES + 1),
            revision: 1,
        };
        assert!(
            access(&store, device("web"), "s2".into(), Some(too_large))
                .await
                .is_err()
        );
    }
}
