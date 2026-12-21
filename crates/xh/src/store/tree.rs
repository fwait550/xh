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

pub(super) fn head(db: &Connection, session: &str) -> Result<Option<String>> {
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
    let mut entries: Vec<_> = turn
        .tools
        .iter()
        .map(|step| {
            (
                step.at,
                format!("t{}", step.index),
                if step.is_worker() { "worker" } else { "tool" },
                step.to_string(),
            )
        })
        .collect();
    entries.extend(
        turn.guidance
            .iter()
            .enumerate()
            .map(|(i, input)| (input.at, format!("g{i}"), "user", input.prompt.clone())),
    );
    entries.sort_by_key(|e| e.0);
    for (at, suffix, kind, label) in entries {
        if let Some(part) = turn.output.get(from..at.offset)
            && !part.is_empty()
        {
            let before = if let Some(i) = suffix.strip_prefix('t') {
                format!("s{i}")
            } else {
                format!("p{}", &suffix[1..])
            };
            push(&before, "assistant", part);
            from = at.offset;
        }
        push(&suffix, kind, &label);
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
    // A partial turn stops before completion. Its statistics summarize the
    // full future turn, so they are never visible on a historical slice.
    turn.stats = None;
    // Adjacent user messages have no assistant node between them. Branching
    // immediately before one selects the preceding real user node.
    if suffix == "u" || suffix.starts_with('g') {
        let keep = if suffix == "u" {
            0
        } else {
            suffix[1..]
                .parse::<usize>()?
                .checked_add(1)
                .context("invalid cursor")?
        };
        let at = turn.guidance.get(keep).context("missing next input")?.at;
        ensure!(
            turn.output.is_char_boundary(at.offset),
            "invalid history position"
        );
        turn.output.truncate(at.offset);
        turn.tools.retain(|s| s.at < at);
        turn.guidance.truncate(keep);
        turn.context_tokens = None;
        turn.boundary = Some(crate::protocol::Boundary::Before(at));
        turn.status = Status::Completed;
        turn.error = None;
        return Ok(());
    }
    let index: usize = suffix.get(1..).context("missing node")?.parse()?;
    let at = if suffix.starts_with('p') {
        turn.guidance.get(index).context("input not found")?.at
    } else {
        turn.tools
            .iter()
            .find(|s| s.index == index)
            .context("tool not found")?
            .at
    };
    ensure!(
        turn.output.is_char_boundary(at.offset),
        "invalid history position"
    );
    use crate::protocol::Boundary;
    turn.boundary = Some(if suffix.starts_with('t') {
        Boundary::Through(at)
    } else {
        Boundary::Before(at)
    });
    turn.context_tokens = None;
    turn.output.truncate(at.offset);
    turn.guidance.retain(|g| g.at < at);
    if suffix.starts_with('p') {
        turn.tools.retain(|step| step.at < at);
    } else {
        turn.tools
            .retain(|s| s.index < index || (suffix.starts_with('t') && s.index == index));
    }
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
            stmt.query_row([session, id], |r| Ok((read_turn(r)?, r.get(11)?)))?;
        project(&mut turn, suffix)?;
        turns.push(turn);
        cursor = parent;
    }
    turns.reverse();
    Ok(Some(turns))
}

/// Return the active path, including partial turns at branch points.
pub(super) fn branch(db: &Connection, session: &str) -> Result<Vec<(String, Turn)>> {
    let Some(mut cursor) = head(db, session)? else {
        let mut stmt=db.prepare_cached("SELECT id,prompt,output,status,error,tools,choice,context_tokens,guidance,max_requests,stats FROM turns WHERE session=? ORDER BY ordinal")?;
        return Ok(stmt
            .query_map([session], |row| {
                let turn = read_turn(row)?;
                Ok((format!("{}:a", turn.id), turn))
            })?
            .collect::<rusqlite::Result<_>>()?);
    };
    let mut stmt = db.prepare_cached(AT_NODE)?;
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while !cursor.is_empty() {
        ensure!(seen.insert(cursor.clone()), "branch cursor cycle");
        let (id, suffix) = cursor.split_once(':').context("invalid branch cursor")?;
        let (mut turn, parent): (Turn, String) =
            stmt.query_row([session, id], |r| Ok((read_turn(r)?, r.get(11)?)))?;
        project(&mut turn, suffix)?;
        rows.push((cursor, turn));
        cursor = parent;
    }
    rows.reverse();
    Ok(rows)
}

/// Load one projected tree node without loading any ancestor turn payload.
pub(super) fn node_turn(db: &Connection, session: &str, node: &str) -> Result<(Turn, String)> {
    let (id, suffix) = node.split_once(':').context("invalid branch cursor")?;
    let (mut turn, parent) = db
        .prepare_cached(AT_NODE)?
        .query_row([session, id], |row| Ok((read_turn(row)?, row.get(11)?)))?;
    project(&mut turn, suffix)?;
    Ok((turn, parent))
}

pub(super) fn parent_node(db: &Connection, session: &str, id: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT node FROM parents WHERE session=? AND id=?",
            params![session, id],
            |row| row.get(0),
        )
        .optional()?)
}

const AT_NODE: &str =
    "SELECT t.id,prompt,output,status,error,tools,choice,context_tokens,guidance,max_requests,stats,p.node
    FROM turns t JOIN parents p ON p.session=t.session AND p.id=t.id
    WHERE t.session=? AND t.id=?";

impl Store {
    pub async fn tree(&self, session: String) -> Result<(u64, Vec<Node>, Option<String>)> {
        self.run(move |db| {
            let (_, seq) = header(db, &session)?;
            let mut stmt = db.prepare(
                "SELECT t.id,prompt,output,status,error,tools,choice,context_tokens,guidance,max_requests,stats,p.node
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
                let parent: Option<String> = r.get(11)?;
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
                    Ok((read_turn(r)?, r.get(11)?))
                })
                .optional()?
                .context("turn not found")?;
            let path = nodes(&turn, &parent);
            let node = path
                .iter()
                .find(|n| n.id == target)
                .context("unknown tree node")?;
            let (next, draft) = if suffix == "u" {
                (parent, Some(turn.prompt))
            } else if let Some(index) = suffix.strip_prefix('g') {
                let i: usize = index.parse()?;
                let message = turn.guidance.get(i).context("unknown message")?;
                (
                    node.parent.clone().context("missing input parent")?,
                    Some(message.prompt.clone()),
                )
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
