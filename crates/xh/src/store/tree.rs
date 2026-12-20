//! Branches reference immutable turns. A cursor can also point into a turn,
//! immediately before or after one tool, without replaying its side effects.
use super::{Store, header, read_turn};
use crate::protocol::{MAX_TURNS, Node, Snapshot, Status, Turn};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};

pub(super) const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS heads(session TEXT PRIMARY KEY REFERENCES sessions(id),node TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS parents(session TEXT NOT NULL,id TEXT NOT NULL,node TEXT NOT NULL,
    PRIMARY KEY(session,id),FOREIGN KEY(session,id) REFERENCES turns(session,id));
CREATE TRIGGER IF NOT EXISTS branch_append AFTER INSERT ON turns
WHEN EXISTS(SELECT 1 FROM heads WHERE session=NEW.session)
BEGIN
    INSERT INTO parents SELECT NEW.session,NEW.id,node FROM heads WHERE session=NEW.session;
    UPDATE heads SET node=NEW.id||':a' WHERE session=NEW.session;
END;";

fn head(db: &Connection, session: &str) -> Result<Option<String>> {
    Ok(db
        .query_row("SELECT node FROM heads WHERE session=?", [session], |r| {
            r.get(0)
        })
        .optional()?)
}

fn nodes(turn: &Turn, parent: &str) -> Vec<Node> {
    let mut nodes = vec![];
    let mut prev = (!parent.is_empty()).then(|| parent.to_owned());
    let mut push = |suffix: &str, kind: &str, label: &str| {
        let id = format!("{}:{suffix}", turn.id);
        let mut label = label
            .split_whitespace()
            .take(96)
            .collect::<Vec<_>>()
            .join(" ");
        label.truncate(label.floor_char_boundary(192));
        nodes.push(Node {
            id: id.clone(),
            parent: prev.replace(id),
            kind: kind.into(),
            label,
        });
    };
    push("u", "user", &turn.prompt);
    let mut from = 0;
    for step in &turn.tools {
        if let Some(part) = turn.output.get(from..step.at.offset)
            && !part.is_empty()
        {
            push(&format!("s{}", step.index), "assistant", part);
            from = step.at.offset;
        }
        let kind = if step.is_worker() { "worker" } else { "tool" };
        push(&format!("t{}", step.index), kind, &step.to_string());
    }
    let tail = &turn.output[from..];
    if tail.is_empty() {
        push("a", "assistant", &turn.outcome());
    } else {
        push("a", "assistant", tail);
    }
    nodes
}

/// A selected tool is a historical boundary. Preserve the user's request and
/// only the visible output and calls up to that boundary.
fn project(turn: &mut Turn, suffix: &str) -> Result<()> {
    if suffix == "a" {
        return Ok(());
    }
    let index: usize = suffix.get(1..).context("missing node")?.parse()?;
    let step = turn
        .tools
        .iter()
        .find(|s| s.index == index)
        .context("tool not found")?;
    ensure!(
        turn.output.is_char_boundary(step.at.offset),
        "invalid tool position"
    );
    use crate::protocol::Boundary;
    turn.boundary = Some(if suffix.starts_with('t') {
        Boundary::Through(step.at)
    } else {
        Boundary::Before(step.at)
    });
    turn.context_tokens = None;
    turn.output.truncate(step.at.offset);
    turn.tools
        .retain(|s| s.index < index || (suffix.starts_with('t') && s.index == index));
    turn.status = Status::Completed;
    turn.error = None;
    Ok(())
}

pub(super) fn page(
    db: &Connection,
    session: &str,
    before: Option<&str>,
) -> Result<Option<Vec<Turn>>> {
    let Some(mut cursor) = head(db, session)? else {
        return Ok(None);
    };
    if let Some(id) = before {
        cursor = db
            .query_row(
                "SELECT node FROM parents WHERE session=? AND id=?",
                [session, id],
                |r| r.get(0),
            )
            .optional()?
            .context("unknown history cursor")?;
    }
    let mut stmt = db.prepare_cached(AT_NODE)?;
    let mut turns = Vec::new();
    while !cursor.is_empty() && turns.len() < MAX_TURNS {
        let (id, suffix) = cursor.split_once(':').context("invalid branch cursor")?;
        let (mut turn, parent): (Turn, String) =
            stmt.query_row([session, id], |r| Ok((read_turn(r)?, r.get(8)?)))?;
        project(&mut turn, suffix)?;
        turns.push(turn);
        cursor = parent;
    }
    turns.reverse();
    Ok(Some(turns))
}

const AT_NODE: &str = "SELECT t.id,prompt,output,status,error,tools,choice,context_tokens,p.node
    FROM turns t JOIN parents p ON p.session=t.session AND p.id=t.id
    WHERE t.session=? AND t.id=?";

impl Store {
    pub async fn tree(&self, session: String) -> Result<(u64, Vec<Node>, Option<String>)> {
        self.run(move |db| {
            let (_, seq) = header(db, &session)?;
            let mut stmt = db.prepare(
                "SELECT t.id,prompt,output,status,error,tools,choice,context_tokens,p.node
                 FROM turns t LEFT JOIN parents p ON p.session=t.session AND p.id=t.id
                 WHERE t.session=? ORDER BY t.ordinal",
            )?;
            let mut rows = stmt.query([&session])?;
            let mut items = vec![];
            let mut last = String::new();
            // A previous version allowed forks at a worker tool. Reconnect its
            // descendants to the nearest visible ancestor without rewriting history.
            let mut hidden = std::collections::HashMap::<String, String>::new();
            while let Some(r) = rows.next()? {
                let turn = read_turn(r)?;
                let parent: Option<String> = r.get(8)?;
                for mut node in nodes(&turn, parent.as_deref().unwrap_or(&last)) {
                    if let Some(ref mut id) = node.parent
                        && let Some(parent) = hidden.get(id)
                    {
                        id.clone_from(parent);
                    }
                    if node.kind == "worker" {
                        hidden.insert(node.id, node.parent.context("missing worker parent")?);
                    } else {
                        items.push(node);
                    }
                }
                last = format!("{}:a", turn.id);
                ensure!(items.len() <= 30000, "session tree exceeds 30000 entries");
            }
            let active = head(db, &session)?.unwrap_or(last);
            let active = hidden.remove(&active).unwrap_or(active);
            Ok((seq, items, (!active.is_empty()).then_some(active)))
        })
        .await
    }

    pub async fn navigate(
        &self,
        session: String,
        seq: u64,
        target: String,
    ) -> Result<(Snapshot, Option<String>)> {
        self.run(move |db| {
            let tx = db.transaction()?;
            ensure!(
                header(&tx, &session)?.1 == seq,
                "session changed, reopen /tree"
            );
            if head(&tx, &session)?.is_none() {
                // Materialize existing linear history just once, on first navigation.
                tx.execute(
                    "INSERT INTO parents(session,id,node)
                     SELECT session,id,coalesce(lag(id) OVER(ORDER BY ordinal)||':a','')
                     FROM turns WHERE session=?",
                    [&session],
                )?;
            }
            let (id, suffix) = target.split_once(':').context("invalid tree node")?;
            let (turn, parent): (Turn, String) = tx
                .query_row(AT_NODE, params![session, id], |r| {
                    Ok((read_turn(r)?, r.get(8)?))
                })
                .optional()?
                .context("turn not found")?;
            ensure!(
                nodes(&turn, &parent).iter().any(|n| n.id == target),
                "unknown tree node"
            );
            let (next, draft) = if suffix == "u" {
                (parent, Some(turn.prompt))
            } else {
                (target, None)
            };
            tx.execute(
                "INSERT INTO heads VALUES (?1,?2)
                 ON CONFLICT(session) DO UPDATE SET node=excluded.node",
                params![session, next],
            )?;
            tx.execute(
                "UPDATE sessions SET seq=seq+1,activity=(SELECT max(activity)+1 FROM sessions)
                 WHERE id=?",
                [&session],
            )?;
            // Force subscribers crossing the branch change to take a fresh snapshot.
            tx.execute("DELETE FROM events WHERE session=?", [&session])?;
            let snapshot = super::snapshot(&tx, session)?;
            tx.commit()?;
            Ok((snapshot, draft))
        })
        .await
    }
}
