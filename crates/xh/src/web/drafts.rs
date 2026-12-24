use super::auth::Device;
use anyhow::{Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

const FILE: &str = "web-drafts.sqlite3";

#[derive(Deserialize)]
pub(super) struct Draft {
    pub session: String,
    text: String,
    revision: u64,
}

pub(crate) async fn clear(dir: &Path, session: &str) {
    let path = dir.join(FILE);
    let session = session.to_owned();
    let _ = tokio::task::spawn_blocking(move || -> Result<()> {
        if path.is_file() {
            Connection::open(path)?.execute("DELETE FROM drafts WHERE session=?", [session])?;
        }
        Ok(())
    })
    .await;
}

pub(crate) async fn terminal(dir: &Path, session: String, text: Option<String>) -> Result<Value> {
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
    access(dir, device, session, draft).await
}

pub(super) async fn access(
    dir: &Path,
    device: Device,
    session: String,
    draft: Option<Draft>,
) -> Result<Value> {
    crate::protocol::validate_id(&session)?;
    let path = dir.join(FILE);
    tokio::task::spawn_blocking(move || {
        let mut db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS drafts(
            session TEXT, device TEXT, name TEXT, body TEXT, revision INTEGER,
            updated INTEGER, PRIMARY KEY(session,device))",
        )?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM drafts WHERE updated < unixepoch()-2592000", [])?;
        if let Some(d) = draft {
            ensure!(
                d.text.len() <= crate::protocol::MAX_PROMPT_BYTES,
                "draft too large"
            );
            let revision: u64 = tx.query_row(
                "SELECT coalesce(max(revision),0) FROM drafts WHERE session=? AND device=?",
                params![session, device.id],
                |row| row.get(0),
            )?;
            ensure!(
                device.id == "tui" || revision == d.revision,
                "Draft changed in another tab. Reload before saving again."
            );
            tx.execute(
                "INSERT OR REPLACE INTO drafts VALUES(?,?,?,?,?,unixepoch())",
                params![session, device.id, device.name, d.text, revision + 1],
            )?;
            tx.commit()?;
            return Ok(json!({"revision":revision+1}));
        }
        let rows = tx
            .prepare(
                "SELECT device,name,body,revision FROM drafts
                WHERE session=? AND (device=? OR body!='') ORDER BY updated DESC LIMIT 64",
            )?
            .query_map(params![session, device.id], |r| {
                Ok(json!({
                    "device":r.get::<_,String>(0)?,"name":r.get::<_,String>(1)?,
                    "text":r.get::<_,String>(2)?,"revision":r.get::<_,u64>(3)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(json!({"drafts":rows}))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn restore_across_devices_reject_stale_tab_and_forget_deleted_session() {
        let root = tempfile::tempdir().unwrap();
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
        let edit = || access(root.path(), device("phone"), "s".into(), draft());
        let read = || access(root.path(), device("laptop"), "s".into(), None);
        assert_eq!(edit().await.unwrap()["revision"], 1);
        assert!(edit().await.is_err());
        assert_eq!(read().await.unwrap()["drafts"][0]["text"], "hello");
        clear(root.path(), "s").await;
        assert_eq!(read().await.unwrap()["drafts"], json!([]));

        let max_ok = Draft {
            session: "s2".into(),
            text: "x".repeat(crate::protocol::MAX_PROMPT_BYTES),
            revision: 0,
        };
        assert_eq!(
            access(root.path(), device("web"), "s2".into(), Some(max_ok))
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
            access(root.path(), device("web"), "s2".into(), Some(too_large))
                .await
                .is_err()
        );
    }
}
