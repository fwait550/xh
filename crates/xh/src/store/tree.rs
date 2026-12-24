//! Branches reference immutable turns. A cursor can also point into a turn,
//! immediately before or after one tool, without replaying its side effects.
use super::{Store, header, read_turn};
use crate::detail::{Detail, Kind};
use crate::protocol::{Anchor, MAX_TURNS, Node, Snapshot, Status, Turn};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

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

fn add_node(
    nodes: &mut Vec<Node>,
    parent: Option<String>,
    turn: &str,
    suffix: &str,
    kind: &str,
    label: &str,
) {
    let mut label = label
        .split_whitespace()
        .take(96)
        .collect::<Vec<_>>()
        .join(" ");
    label.truncate(label.floor_char_boundary(192));
    nodes.push(Node {
        id: format!("{turn}:{suffix}"),
        parent,
        kind: kind.into(),
        label,
    });
}

fn push_node(
    nodes: &mut Vec<Node>,
    prev: &mut Option<String>,
    turn: &str,
    suffix: &str,
    kind: &str,
    label: &str,
) {
    let id = format!("{turn}:{suffix}");
    let parent = prev.replace(id);
    add_node(nodes, parent, turn, suffix, kind, label);
}

fn push_leaf(
    nodes: &mut Vec<Node>,
    parent: &Option<String>,
    turn: &str,
    suffix: &str,
    kind: &str,
    label: &str,
) {
    add_node(nodes, parent.clone(), turn, suffix, kind, label);
}

fn nodes(turn: &Turn, parent: &str) -> Vec<Node> {
    nodes_with(turn, parent, &[])
}

fn nodes_with(turn: &Turn, parent: &str, thoughts: &[(Anchor, &str)]) -> Vec<Node> {
    let mut nodes = vec![];
    let mut prev = (!parent.is_empty()).then(|| parent.to_owned());
    push_node(&mut nodes, &mut prev, &turn.id, "u", "user", &turn.prompt);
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
    let mut thought = 0;
    for (at, suffix, kind, label) in entries {
        if let Some(part) = turn.output.get(from..at.offset)
            && !part.is_empty()
        {
            let before = if let Some(i) = suffix.strip_prefix('t') {
                format!("s{i}")
            } else {
                format!("p{}", &suffix[1..])
            };
            push_node(&mut nodes, &mut prev, &turn.id, &before, "assistant", part);
            from = at.offset;
        }
        while thought < thoughts.len() && thoughts[thought].0 <= at {
            let text = thoughts[thought].1;
            let suffix = format!("r{thought}");
            push_leaf(&mut nodes, &prev, &turn.id, &suffix, "thinking", text);
            thought += 1;
        }
        push_node(&mut nodes, &mut prev, &turn.id, &suffix, kind, &label);
    }
    while let Some((_, text)) = thoughts.get(thought) {
        let suffix = format!("r{thought}");
        push_leaf(&mut nodes, &prev, &turn.id, &suffix, "thinking", text);
        thought += 1;
    }
    let tail = &turn.output[from..];
    if tail.is_empty() {
        push_node(
            &mut nodes,
            &mut prev,
            &turn.id,
            "a",
            "assistant",
            &turn.outcome(),
        );
    } else {
        push_node(&mut nodes, &mut prev, &turn.id, "a", "assistant", tail);
    }
    nodes
}

fn thinking_by_turn(details: &[Detail]) -> HashMap<&str, Vec<(Anchor, &str)>> {
    let mut thoughts: HashMap<&str, Vec<(Anchor, &str)>> = HashMap::new();
    for detail in details {
        if detail.kind == Kind::Thinking {
            thoughts
                .entry(detail.turn.as_str())
                .or_default()
                .push((detail.at, detail.text.as_str()));
        }
    }
    for list in thoughts.values_mut() {
        list.sort_by_key(|(at, _)| *at);
    }
    thoughts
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
            stmt.query_row([session, id], |r| Ok((read_turn(r)?, r.get(12)?)))?;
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
        let mut stmt=db.prepare_cached("SELECT id,prompt,output,status,error,tools,choice,context_tokens,guidance,max_requests,stats,agent FROM turns WHERE session=? ORDER BY ordinal")?;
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
            stmt.query_row([session, id], |r| Ok((read_turn(r)?, r.get(12)?)))?;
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
        .query_row([session, id], |row| Ok((read_turn(row)?, row.get(12)?)))?;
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
    "SELECT t.id,prompt,output,status,error,tools,choice,context_tokens,guidance,max_requests,stats,t.agent,p.node
    FROM turns t JOIN parents p ON p.session=t.session AND p.id=t.id
    WHERE t.session=? AND t.id=?";

impl Store {
    pub async fn tree(&self, session: String) -> Result<(u64, Vec<Node>, Option<String>)> {
        let rows = self.tree_thoughts(&session).await?;
        self.tree_with_thoughts(session, rows).await
    }

    pub async fn tree_with_thoughts(
        &self,
        session: String,
        rows: Vec<Detail>,
    ) -> Result<(u64, Vec<Node>, Option<String>)> {
        let drafts = self.drafts.clone();
        self.read(move |db| {
            let details = thinking_by_turn(&rows);
            let (_, seq) = header(db, &drafts, &session)?;
            let mut stmt = db.prepare(
                "SELECT t.id,prompt,output,status,error,tools,choice,context_tokens,guidance,max_requests,stats,t.agent,p.node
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
                let parent: Option<String> = r.get(12)?;
                let thoughts = details.get(turn.id.as_str()).map_or(&[][..], Vec::as_slice);
                for mut node in nodes_with(&turn, parent.as_deref().unwrap_or(&last), thoughts) {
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
        let drafts = self.drafts.clone();
        self.run(move |db| {
            let tx = db.transaction()?;
            ensure!(
                header(&tx, &drafts, &session)?.1 == seq,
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
                    Ok((read_turn(r)?, r.get(12)?))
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
            let snapshot = super::snapshot(&tx, &drafts, session)?;
            tx.commit()?;
            Ok((snapshot, draft))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Guidance, ToolStatus};

    fn at(offset: usize, seq: u64) -> Anchor {
        Anchor { offset, seq }
    }

    fn detail(turn: &str, offset: usize, seq: u64, kind: Kind, text: &str) -> Detail {
        Detail {
            at: at(offset, seq),
            turn: turn.into(),
            kind,
            preview: None,
            text: text.into(),
            started_ms: None,
            elapsed_ms: None,
        }
    }

    fn turn() -> Turn {
        Turn {
            guidance: vec![Guidance {
                id: "g".into(),
                prompt: "focus".into(),
                at: at(15, 3),
            }],
            context_tokens: None,
            boundary: None,
            choice: None,
            max_requests: None,
            stats: None,
            id: "t1".into(),
            agent: None,
            prompt: "question".into(),
            output: "0123456789abcdefghij".into(),
            status: Status::Completed,
            steering: false,
            tools: vec![crate::protocol::ToolStep {
                agent: None,
                at: at(10, 2),
                index: 0,
                name: "read".into(),
                status: ToolStatus::Done,
            }],
            error: None,
        }
    }

    #[test]
    fn thinking_details_are_grouped_sorted_and_only_include_thinking() {
        let details = vec![
            detail("t1", 10, 2, Kind::Thinking, "second"),
            detail("t1", 5, 1, Kind::Thinking, "first"),
            detail("t1", 1, 0, Kind::Call(0), "ignored"),
            detail("t1", 2, 0, Kind::Result(0), "ignored too"),
            detail("t2", 3, 4, Kind::Thinking, "other"),
        ];
        let grouped = thinking_by_turn(&details);
        let t1 = grouped.get("t1").expect("t1 details");
        assert_eq!(
            t1.iter().map(|(_, text)| *text).collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(t1[0].0, at(5, 1));
        assert_eq!(t1[1].0, at(10, 2));
        let t2 = grouped.get("t2").expect("t2 details");
        assert_eq!(
            t2.iter().map(|(_, text)| *text).collect::<Vec<_>>(),
            ["other"]
        );
    }

    #[test]
    fn thinking_leaves_follow_at_order_without_changing_real_parents() {
        let turn = turn();
        let details = vec![
            detail("t1", 18, 0, Kind::Thinking, "fourth"),
            detail("t1", 10, 1, Kind::Thinking, "second"),
            detail("t1", 5, 4, Kind::Thinking, "first"),
            detail("t1", 12, 0, Kind::Thinking, "third"),
        ];
        let grouped = thinking_by_turn(&details);
        let nodes = nodes_with(&turn, "base", grouped.get("t1").unwrap());
        assert_eq!(
            nodes
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            [
                "t1:u", "t1:s0", "t1:r0", "t1:r1", "t1:t0", "t1:p0", "t1:r2", "t1:g0", "t1:r3",
                "t1:a"
            ]
        );
        assert_eq!(
            nodes
                .iter()
                .map(|node| node.parent.as_deref())
                .collect::<Vec<_>>(),
            [
                Some("base"),
                Some("t1:u"),
                Some("t1:s0"),
                Some("t1:s0"),
                Some("t1:s0"),
                Some("t1:t0"),
                Some("t1:p0"),
                Some("t1:p0"),
                Some("t1:g0"),
                Some("t1:g0"),
            ]
        );
        assert_eq!(
            nodes
                .iter()
                .filter(|node| node.kind == "thinking")
                .map(|node| (node.id.as_str(), node.label.as_str()))
                .collect::<Vec<_>>(),
            [
                ("t1:r0", "first"),
                ("t1:r1", "second"),
                ("t1:r2", "third"),
                ("t1:r3", "fourth"),
            ]
        );
        // The real navigation path is identical to the detail-free projection.
        let real: Vec<_> = nodes
            .iter()
            .filter(|node| node.kind != "thinking")
            .cloned()
            .collect();
        assert_eq!(real, nodes_with(&turn, "base", &[]));
    }
}
