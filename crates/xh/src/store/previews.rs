//! Persistent UI details stored alongside sessions, with legacy display import.
use super::{
    Store,
    feed::{View, now_ms},
    tree,
};
use crate::{
    detail::{Detail, Details, Kind, Preview},
    protocol::{Boundary, MAX_TURNS, ToolStep, Turn},
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params, types::Value};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

const LEGACY_FILE: &str = "previews.sqlite3";
const IMPORTED: &str = "legacy_previews";
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_DETAIL_BYTES: usize = 256 * 1024;
const MAX_HISTORY_JSON: usize = 1024 * 1024;

type AgentBatch = (Vec<u8>, Vec<ToolStep>, String, Vec<Detail>);
type AgentRow = (Vec<u8>, Vec<ToolStep>, String);

const SCHEMA: &str = "
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS preview_details (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    agent TEXT NOT NULL,
    turn TEXT NOT NULL,
    kind TEXT NOT NULL,
    at_offset INTEGER NOT NULL,
    at_seq INTEGER NOT NULL,
    payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS preview_details_turn
    ON preview_details(session, agent, turn);
CREATE TABLE IF NOT EXISTS preview_turns (
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    agent TEXT NOT NULL,
    turn TEXT NOT NULL,
    saved INTEGER NOT NULL,
    fingerprint BLOB NOT NULL,
    tools TEXT NOT NULL,
    PRIMARY KEY(session, agent, turn)
);
CREATE TABLE IF NOT EXISTS preview_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";

fn enabled() -> bool {
    std::env::var_os("XH_PREVIEWS").is_none_or(|s| s != "0")
}

pub(super) fn ensure_schema(db: &Connection) -> Result<()> {
    let ready: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_master WHERE type='table' AND name='preview_details'
        ) AND EXISTS(
            SELECT 1 FROM sqlite_master WHERE type='table' AND name='preview_turns'
        ) AND EXISTS(
            SELECT 1 FROM sqlite_master WHERE type='table' AND name='preview_meta'
        )",
        [],
        |row| row.get(0),
    )?;
    if !ready {
        db.execute_batch(SCHEMA)?;
    }
    Ok(())
}

#[cfg(unix)]
fn has_write_headroom(db: &Connection, archive_dir: Option<&Path>, rows: &[Detail]) -> bool {
    use rustix::process::{Resource, getrlimit};
    let Some(limit) = getrlimit(Resource::Fsize).current else {
        return true;
    };
    let Some(dir) = archive_dir else {
        return true;
    };
    let payload_bytes = rows
        .iter()
        .map(|row| {
            u64::try_from(row.text.len().min(MAX_TEXT_BYTES))
                .unwrap_or(u64::MAX)
                .saturating_add(1024)
        })
        .fold(0u64, u64::saturating_add)
        .saturating_add(64 * 1024);
    let db_path = dir.join("sessions.sqlite3");
    let wal_path = dir.join("sessions.sqlite3-wal");
    let file_len = |path: &Path| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if file_len(&wal_path).saturating_add(payload_bytes) > limit {
        let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    file_len(&db_path).saturating_add(payload_bytes) <= limit
        && file_len(&wal_path).saturating_add(payload_bytes) <= limit
}

#[cfg(not(unix))]
fn has_write_headroom(_db: &Connection, _archive_dir: Option<&Path>, _rows: &[Detail]) -> bool {
    true
}

pub(super) fn delete_agent(tx: &Transaction<'_>, session: &str, agent: &str) -> Result<()> {
    let agent = normalize_agent(agent);
    tx.execute(
        "DELETE FROM preview_details WHERE session=?1 AND agent=?2",
        params![session, agent],
    )?;
    tx.execute(
        "DELETE FROM preview_turns WHERE session=?1 AND agent=?2",
        params![session, agent],
    )?;
    Ok(())
}

fn normalize_agent(agent: &str) -> &str {
    if agent.is_empty() || agent == "main" {
        ""
    } else {
        agent
    }
}

fn kind_key(kind: &Kind) -> String {
    match kind {
        Kind::Thinking => "thinking".into(),
        Kind::Call(index) => format!("call:{index}"),
        Kind::Result(index) => format!("result:{index}"),
    }
}

fn clip(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

fn strip_pixels(preview: &mut Preview) {
    match preview {
        Preview::Image { raster, .. } => *raster = None,
        Preview::Batch { files } => files.iter_mut().for_each(strip_pixels),
        _ => (),
    }
}

/// Keep one stored row bounded and free of decoded image pixels.
fn prepare_detail(mut detail: Detail) -> Detail {
    if let Some(preview) = detail.preview.as_mut() {
        strip_pixels(preview);
    }
    clip(&mut detail.text, MAX_TEXT_BYTES);
    if !detail_fits(&detail) {
        detail.preview = None;
        if !detail_fits(&detail) {
            detail.text.clear();
        }
    }
    detail
}

fn detail_fits(detail: &Detail) -> bool {
    serde_json::to_vec(detail).is_ok_and(|bytes| bytes.len() <= MAX_DETAIL_BYTES)
}

fn insert_detail(db: &Connection, session: &str, agent: &str, detail: &Detail) -> Result<()> {
    let payload = serde_json::to_string(detail)?;
    let at_offset = i64::try_from(detail.at.offset).unwrap_or(i64::MAX);
    let at_seq = i64::try_from(detail.at.seq).unwrap_or(i64::MAX);
    db.execute(
        "INSERT INTO preview_details
            (session, agent, turn, kind, at_offset, at_seq, payload)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            session,
            agent,
            detail.turn,
            kind_key(&detail.kind),
            at_offset,
            at_seq,
            payload
        ],
    )?;
    Ok(())
}

#[cfg(test)]
fn update_detail(db: &Connection, id: i64, detail: &Detail) -> Result<()> {
    let payload = serde_json::to_string(detail)?;
    db.execute(
        "UPDATE preview_details SET payload=?1 WHERE id=?2",
        params![payload, id],
    )?;
    Ok(())
}

fn rows_for_turn(
    db: &Connection,
    session: &str,
    agent: &str,
    turn: &str,
) -> Result<Vec<(i64, String)>> {
    let mut stmt = db.prepare(
        "SELECT id, payload FROM preview_details
         WHERE session=?1 AND agent=?2 AND turn=?3 ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![session, agent, turn], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
fn existing_detail(
    db: &Connection,
    session: &str,
    agent: &str,
    detail: &Detail,
) -> Result<Option<(i64, Detail)>> {
    let kind = kind_key(&detail.kind);
    let mut stmt = db.prepare(
        "SELECT id, payload FROM preview_details
         WHERE session=?1 AND agent=?2 AND turn=?3 AND kind=?4
         ORDER BY id DESC",
    )?;
    let rows = stmt
        .query_map(params![session, agent, detail.turn, kind], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, payload) in rows {
        if let Ok(row) = serde_json::from_str::<Detail>(&payload)
            && row.at == detail.at
            && row.kind == detail.kind
            && row.turn == detail.turn
        {
            return Ok(Some((id, row)));
        }
    }
    Ok(None)
}

#[cfg(test)]
fn update_timing(db: &Connection, session: &str, agent: &str, detail: &Detail) -> Result<()> {
    let kind = kind_key(&detail.kind);
    let mut stmt = db.prepare(
        "SELECT id, payload FROM preview_details
         WHERE session=?1 AND agent=?2 AND turn=?3 AND kind=?4
         ORDER BY id DESC",
    )?;
    let rows = stmt
        .query_map(params![session, agent, detail.turn, kind], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, payload) in rows {
        if let Ok(mut row) = serde_json::from_str::<Detail>(&payload)
            && row.at == detail.at
            && row.kind == detail.kind
            && row.turn == detail.turn
            && row.started_ms == detail.started_ms
        {
            row.elapsed_ms = detail.elapsed_ms;
            update_detail(db, id, &row)?;
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(test)]
fn save_live(db: &Connection, session: &str, agent: &str, detail: Detail) -> Result<()> {
    // Timestamp-only updates carry no text and adjust an existing activity row.
    if detail.text.is_empty()
        && detail.elapsed_ms.is_some()
        && !matches!(detail.kind, Kind::Result(_))
    {
        return update_timing(db, session, agent, &detail);
    }
    let incoming = prepare_detail(detail);
    if matches!(incoming.kind, Kind::Thinking) {
        let latest: Option<(i64, Detail)> = db
            .query_row(
                "SELECT id, payload FROM preview_details
                 WHERE session=?1 AND agent=?2 AND turn=?3
                 ORDER BY id DESC LIMIT 1",
                params![session, agent, incoming.turn],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .and_then(|(id, payload)| serde_json::from_str(&payload).ok().map(|row| (id, row)));
        if let Some((id, mut previous)) = latest
            && previous.kind == Kind::Thinking
            && previous.turn == incoming.turn
            && previous.at == incoming.at
            && previous.text.len() + incoming.text.len() <= MAX_TEXT_BYTES
        {
            previous.text.push_str(&incoming.text);
            previous.elapsed_ms = incoming.elapsed_ms;
            return update_detail(db, id, &previous);
        }
        insert_detail(db, session, agent, &incoming)?;
        return Ok(());
    }
    if let Some((id, previous)) = existing_detail(db, session, agent, &incoming)? {
        let merged = if incoming.text.is_empty() && incoming.elapsed_ms.is_some() {
            Detail {
                elapsed_ms: incoming.elapsed_ms,
                started_ms: incoming.started_ms.or(previous.started_ms),
                ..previous
            }
        } else {
            Detail {
                started_ms: incoming.started_ms.or(previous.started_ms),
                elapsed_ms: incoming.elapsed_ms.or(previous.elapsed_ms),
                ..incoming
            }
        };
        return update_detail(db, id, &merged);
    }
    insert_detail(db, session, agent, &incoming)?;
    Ok(())
}

fn replace_turn(
    tx: &Transaction<'_>,
    session: &str,
    agent: &str,
    turn: &str,
    rows: Vec<Detail>,
) -> Result<()> {
    tx.execute(
        "DELETE FROM preview_details WHERE session=?1 AND agent=?2 AND turn=?3",
        params![session, agent, turn],
    )?;
    for row in rows {
        let row = prepare_detail(row);
        insert_detail(tx, session, agent, &row)?;
    }
    Ok(())
}

fn legacy_path(path: &Path) -> Option<PathBuf> {
    if path == Path::new(":memory:") {
        return None;
    }
    Some(path.with_file_name(LEGACY_FILE))
}

#[derive(Deserialize)]
struct LegacyCached {
    #[serde(default)]
    rows: Vec<Detail>,
}

fn imported(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM preview_meta WHERE key=?1)",
        [IMPORTED],
        |row| row.get(0),
    )?)
}

fn import_legacy(db: &mut Connection, path: &Path) -> Result<()> {
    let Some(path) = legacy_path(path) else {
        return Ok(());
    };
    if !path.exists() {
        return Ok(());
    }
    let Ok(legacy) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Ok(());
    };
    let _ = legacy.busy_timeout(Duration::from_millis(750));
    let has_table: bool = match legacy.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='previews')",
        [],
        |row| row.get(0),
    ) {
        Ok(value) => value,
        Err(_) => return Ok(()),
    };
    if !has_table {
        return Ok(());
    }
    let rows: Vec<(String, String, String, Vec<u8>)> = {
        let Ok(mut stmt) =
            legacy.prepare("SELECT session, agent, turn, payload FROM previews ORDER BY rowid")
        else {
            return Ok(());
        };
        let Ok(rows) = stmt
            .query_map([], |row| {
                let payload = match row.get::<_, Value>(3)? {
                    Value::Blob(bytes) => bytes,
                    Value::Text(text) => text.into_bytes(),
                    _ => Vec::new(),
                };
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, payload))
            })
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        else {
            return Ok(());
        };
        rows
    };
    let tx = db.transaction()?;
    for (session, agent, turn, payload) in rows {
        let Ok(cached) = serde_json::from_slice::<LegacyCached>(&payload) else {
            continue;
        };
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [&session],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !exists {
            continue;
        }
        let agent = normalize_agent(&agent);
        for row in cached.rows {
            if row.turn != turn {
                continue;
            }
            // Old child fingerprints/tools are intentionally display-only.
            let row = prepare_detail(row);
            insert_detail(&tx, &session, agent, &row)?;
        }
    }
    tx.execute(
        "INSERT INTO preview_meta(key,value) VALUES(?1,'1')
         ON CONFLICT(key) DO UPDATE SET value='1'",
        [IMPORTED],
    )?;
    tx.commit()?;
    Ok(())
}

/// Prepare detail tables and import recognizable legacy cache rows once.
pub(super) fn initialize(db: &mut Connection, path: &Path) -> Result<()> {
    ensure_schema(db)?;
    if !enabled() || imported(db)? {
        return Ok(());
    }
    import_legacy(db, path)
}

fn prepare_db(db: &mut Connection, archive_dir: Option<&Path>) -> Result<()> {
    match archive_dir {
        Some(dir) => initialize(db, &dir.join("sessions.sqlite3")),
        None => ensure_schema(db),
    }
}

pub(super) fn restore_agent_turn_tools(
    db: &Connection,
    session: &str,
    agent: &str,
    turn: &mut Turn,
) -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    let agent = normalize_agent(agent);
    let row: Option<(Vec<u8>, String)> = db
        .query_row(
            "SELECT fingerprint, tools FROM preview_turns
             WHERE session=?1 AND agent=?2 AND turn=?3",
            params![session, agent, turn.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((fp, tools_json)) = row
        && fp.as_slice() == fingerprint(turn).as_slice()
        && let Ok(tools) = serde_json::from_str::<Vec<ToolStep>>(&tools_json)
    {
        turn.tools = tools;
    }
    Ok(())
}

fn fingerprint(turn: &Turn) -> [u8; 32] {
    let mut ctx = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
    ctx.update(turn.prompt.as_bytes());
    ctx.update(&[0]);
    ctx.update(turn.output.as_bytes());
    let digest = ctx.finish();
    let mut out = [0; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn visible(row: &Detail, turn: &Turn) -> bool {
    if row.turn != turn.id {
        return false;
    }
    match row.kind {
        Kind::Thinking => match turn.boundary {
            None => true,
            Some(Boundary::Through(at)) => row.at <= at,
            Some(Boundary::Before(at)) => row.at.offset < at.offset,
        },
        Kind::Call(index) | Kind::Result(index) => {
            turn.tools.iter().any(|step| step.index == index)
        }
    }
}

fn focus_match(kind: &Kind, focus: Option<&Kind>) -> bool {
    match focus {
        None => true,
        Some(Kind::Thinking) => matches!(kind, Kind::Thinking),
        Some(Kind::Call(index)) | Some(Kind::Result(index)) => {
            matches!(kind, Kind::Call(other) | Kind::Result(other) if other == index)
        }
    }
}

impl Store {
    #[cfg(test)]
    pub(crate) async fn save_detail(
        &self,
        session: &str,
        agent: &str,
        detail: &Detail,
    ) -> Result<()> {
        if !enabled() {
            return Ok(());
        }
        let session = session.to_owned();
        let agent = normalize_agent(agent).to_owned();
        let detail = detail.clone();
        let archive_dir = self.archive_dir().map(Path::to_path_buf);
        self.run(move |db| {
            prepare_db(db, archive_dir.as_deref())?;
            let tx = db.transaction()?;
            save_live(&tx, &session, &agent, detail)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn history_details(
        &self,
        session: &str,
        agent: Option<&str>,
        turns: &[String],
        focus: Option<&Kind>,
    ) -> Result<Vec<Detail>> {
        ensure!(
            (1..=MAX_TURNS).contains(&turns.len()),
            "detail batch must contain 1..={MAX_TURNS} turns"
        );
        if !enabled() {
            return Ok(vec![]);
        }
        let session = session.to_owned();
        let agent = normalize_agent(agent.unwrap_or("")).to_owned();
        let mut seen = HashSet::new();
        let turns: Vec<String> = turns
            .iter()
            .filter(|turn| seen.insert((*turn).clone()))
            .cloned()
            .collect();
        let focus = focus.cloned();
        self.read(move |db| {
            let main = agent.is_empty();
            let branch: HashMap<String, Turn> = if main {
                tree::branch(db, &session)?
                    .into_iter()
                    .map(|(_, turn)| (turn.id.clone(), turn))
                    .collect()
            } else {
                HashMap::new()
            };
            struct Candidate {
                turn_index: usize,
                order: i64,
                priority: u8,
                size: usize,
                detail: Detail,
            }
            let mut candidates = vec![];
            for (turn_index, turn_id) in turns.iter().enumerate() {
                let turn = if main {
                    let Some(turn) = branch.get(turn_id) else {
                        continue;
                    };
                    Some(turn)
                } else {
                    None
                };
                for (order, payload) in rows_for_turn(db, &session, &agent, turn_id)? {
                    let Ok(detail) = serde_json::from_str::<Detail>(&payload) else {
                        continue;
                    };
                    if detail.turn != *turn_id || !focus_match(&detail.kind, focus.as_ref()) {
                        continue;
                    }
                    if let Some(turn) = turn
                        && !visible(&detail, turn)
                    {
                        continue;
                    }
                    let priority = match detail.kind {
                        Kind::Thinking => 0,
                        Kind::Call(_) => 1,
                        Kind::Result(_) => 2,
                    };
                    candidates.push(Candidate {
                        turn_index,
                        order,
                        priority,
                        size: payload.len(),
                        detail,
                    });
                }
            }
            // Thinking summaries win the byte budget; output stays chronological.
            candidates.sort_by_key(|row| (row.priority, row.turn_index, row.order));
            let mut used = 2usize;
            let mut chosen = vec![];
            for row in candidates {
                let extra = row.size + usize::from(!chosen.is_empty());
                if used + extra <= MAX_HISTORY_JSON {
                    used += extra;
                    chosen.push(row);
                }
            }
            chosen.sort_by_key(|row| (row.turn_index, row.order));
            Ok(chosen.into_iter().map(|row| row.detail).collect())
        })
        .await
    }

    pub(crate) async fn tree_thoughts(&self, session: &str) -> Result<Vec<Detail>> {
        if !enabled() {
            return Ok(vec![]);
        }
        let session = session.to_owned();
        self.read(move |db| {
            let mut stmt = db.prepare(
                "SELECT payload FROM preview_details
                 WHERE session=?1 AND agent='' AND kind='thinking'
                 ORDER BY id",
            )?;
            let payloads = stmt
                .query_map([&session], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut rows = Vec::with_capacity(payloads.len());
            for payload in payloads {
                if let Ok(detail) = serde_json::from_str::<Detail>(&payload)
                    && detail.kind == Kind::Thinking
                {
                    rows.push(detail);
                }
            }
            Ok(rows)
        })
        .await
    }

    #[cfg(test)]
    pub(super) async fn stored_thoughts(&self, session: &str) -> Result<Vec<Detail>> {
        if !enabled() {
            return Ok(vec![]);
        }
        let session = session.to_owned();
        self.read(move |db| {
            let branch = tree::branch(db, &session)?;
            let mut rows = vec![];
            for (_, turn) in branch {
                for (_, payload) in rows_for_turn(db, &session, "", &turn.id)? {
                    let Ok(detail) = serde_json::from_str::<Detail>(&payload) else {
                        continue;
                    };
                    if detail.turn != turn.id
                        || detail.kind != Kind::Thinking
                        || !visible(&detail, &turn)
                    {
                        continue;
                    }
                    rows.push(detail);
                }
            }
            Ok(rows)
        })
        .await
    }

    pub(crate) async fn load_previews(&self, session: &str) -> Details {
        if !enabled() {
            return Details::default();
        }
        let session = session.to_owned();
        let rows = self
            .read(move |db| {
                let mut result = vec![];
                for (_, payload) in rows_agent(db, &session, "").unwrap_or_default() {
                    if let Ok(detail) = serde_json::from_str::<Detail>(&payload) {
                        result.push(detail);
                    }
                }
                Ok(result)
            })
            .await
            .unwrap_or_default();
        let mut result = Details::default();
        for detail in rows {
            result.push(detail);
        }
        result
    }

    pub(super) async fn restore_agent_previews(&self, session: &str, agent: &str, view: &mut View) {
        if !enabled() {
            return;
        }
        let session = session.to_owned();
        let agent = normalize_agent(agent).to_owned();
        let loaded: Vec<AgentBatch> = self
            .read(move |db| {
                let batches = agent_batches(db, &session, &agent)?;
                let mut result = vec![];
                for (fingerprint, tools, turn) in batches {
                    let rows = rows_for_turn(db, &session, &agent, &turn)
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|(_, payload)| serde_json::from_str::<Detail>(&payload).ok())
                        .collect();
                    result.push((fingerprint, tools, turn, rows));
                }
                Ok(result)
            })
            .await
            .unwrap_or_default();
        let mut loaded: Vec<Option<AgentBatch>> = loaded.into_iter().map(Some).collect();
        // Match exact turn ID first, then newest fingerprint so repeated tasks keep distinct results.
        let mut matched = vec![];
        for turn in view.snapshot.turns.iter_mut().rev() {
            let key = fingerprint(turn);
            let index = loaded
                .iter()
                .position(|batch| {
                    batch
                        .as_ref()
                        .is_some_and(|(fp, _, id, _)| *id == turn.id && *fp == key)
                })
                .or_else(|| {
                    loaded
                        .iter()
                        .position(|batch| batch.as_ref().is_some_and(|(fp, _, _, _)| *fp == key))
                });
            let Some(index) = index else {
                continue;
            };
            let Some((_, tools, _, mut rows)) = loaded[index].take() else {
                continue;
            };
            turn.tools = tools;
            for row in &mut rows {
                row.turn.clone_from(&turn.id);
            }
            matched.push(rows);
        }
        for row in matched.into_iter().rev().flatten() {
            view.details.push(row);
        }
    }

    pub(super) async fn save_agent_previews(
        &self,
        session: &str,
        agent: &str,
        turn: &Turn,
        details: &Details,
    ) {
        self.save(session, agent, &turn.id, details, Some(turn))
            .await;
    }

    pub(crate) async fn save_previews(&self, session: &str, turn: &str, details: &Details) {
        self.save(session, "", turn, details, None).await;
    }

    async fn save(
        &self,
        session: &str,
        agent: &str,
        turn: &str,
        details: &Details,
        child: Option<&Turn>,
    ) {
        if !enabled() {
            return;
        }
        let Some(now) = now_ms() else {
            return;
        };
        let mut rows = details.rows_for_save(turn);
        if rows.is_empty() && child.is_none() {
            return;
        }
        for row in &mut rows {
            if let Some(preview) = row.preview.as_mut() {
                strip_pixels(preview);
            }
        }
        let session = session.to_owned();
        let agent = normalize_agent(agent).to_owned();
        let turn = turn.to_owned();
        let child = child.map(|turn| (fingerprint(turn), turn.tools.clone()));
        let archive_dir = self.archive_dir().map(Path::to_path_buf);
        // A missing or unwritable preview store must never fail the actual turn.
        let _ = self
            .run(move |db| {
                prepare_db(db, archive_dir.as_deref())?;
                if !has_write_headroom(db, archive_dir.as_deref(), &rows) {
                    return Ok(());
                }
                let tx = db.transaction()?;
                replace_turn(&tx, &session, &agent, &turn, rows)?;
                if let Some((fingerprint, tools)) = child {
                    let tools = serde_json::to_string(&tools)?;
                    tx.execute(
                        "INSERT INTO preview_turns
                            (session, agent, turn, saved, fingerprint, tools)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                         ON CONFLICT(session, agent, turn) DO UPDATE SET
                            saved=excluded.saved,
                            fingerprint=excluded.fingerprint,
                            tools=excluded.tools",
                        params![
                            session,
                            agent,
                            turn,
                            i64::try_from(now).unwrap_or(i64::MAX),
                            &fingerprint[..],
                            tools
                        ],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .await;
    }
}

fn rows_agent(db: &Connection, session: &str, agent: &str) -> Result<Vec<(i64, String)>> {
    let mut stmt = db.prepare(
        "SELECT id, payload FROM preview_details
         WHERE session=?1 AND agent=?2 ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![session, agent], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn agent_batches(db: &Connection, session: &str, agent: &str) -> Result<Vec<AgentRow>> {
    let mut stmt = db.prepare(
        "SELECT fingerprint, tools, turn FROM preview_turns
         WHERE session=?1 AND agent=?2 ORDER BY saved DESC, rowid DESC",
    )?;
    let rows = stmt
        .query_map(params![session, agent], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut result = vec![];
    for (fingerprint, tools, turn) in rows {
        let Ok(tools) = serde_json::from_str::<Vec<ToolStep>>(&tools) else {
            continue;
        };
        result.push((fingerprint, tools, turn));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        detail::Kind,
        protocol::{Anchor, ToolStatus, Turn},
    };
    use rusqlite::Connection;

    fn detail(turn: &str, offset: usize, kind: Kind, text: &str) -> Detail {
        Detail {
            at: Anchor { offset, seq: 0 },
            turn: turn.into(),
            kind,
            preview: None,
            text: text.into(),
            started_ms: None,
            elapsed_ms: None,
        }
    }

    async fn setup() -> (tempfile::TempDir, Store, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let store = Store::open(path.clone()).await.unwrap();
        store.create("s", "test", None, None, None).await.unwrap();
        {
            let mut db = store.conn.lock().unwrap();
            initialize(&mut db, &path).unwrap();
        }
        (dir, store, path)
    }

    fn tool(index: usize, offset: usize) -> ToolStep {
        ToolStep {
            agent: None,
            at: Anchor { offset, seq: 0 },
            index,
            name: format!("tool{index}"),
            status: ToolStatus::Done,
        }
    }

    fn add_turn(db: &Connection, session: &str, id: &str, ordinal: i64, tools: &[ToolStep]) {
        db.execute(
            "INSERT INTO turns
                (session, id, ordinal, prompt, output, status, tools)
             VALUES (?1, ?2, ?3, 'prompt', 'output', 'completed', ?4)",
            params![session, id, ordinal, serde_json::to_string(tools).unwrap()],
        )
        .unwrap();
    }

    fn turn(id: &str) -> Turn {
        Turn {
            guidance: vec![],
            context_tokens: None,
            max_requests: None,
            stats: None,
            boundary: None,
            id: id.into(),
            agent: None,
            prompt: "prompt".into(),
            output: "output".into(),
            status: crate::protocol::Status::Completed,
            steering: false,
            choice: None,
            error: None,
            tools: vec![],
        }
    }

    #[tokio::test]
    async fn carries_limited_details_without_pixels_or_eviction() {
        let (_dir, store, _path) = setup().await;
        let huge = "x".repeat(MAX_TEXT_BYTES * 3);
        {
            let db = store.conn.lock().unwrap();
            add_turn(&db, "s", "t1", 0, &[tool(0, 0)]);
        }
        store
            .save_detail("s", "", &detail("t1", 0, Kind::Thinking, "plan"))
            .await
            .unwrap();
        // Thinking deltas coalesce into one bounded row.
        store
            .save_detail("s", "", &detail("t1", 0, Kind::Thinking, " more"))
            .await
            .unwrap();
        store
            .save_detail("s", "", &detail("t1", 1, Kind::Result(0), &huge))
            .await
            .unwrap();
        let snapshot = store
            .history_details("s", None, &["t1".into()], Some(&Kind::Thinking))
            .await
            .unwrap();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].text, "plan more");
        let all = store
            .history_details("s", None, &["t1".into()], None)
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].text.len(), MAX_TEXT_BYTES);
        assert!(serde_json::to_vec(&all).unwrap().len() <= MAX_HISTORY_JSON);

        // No time or global-size eviction: save many turns and keep the first.
        {
            let db = store.conn.lock().unwrap();
            for n in 2..70 {
                add_turn(&db, "s", &format!("t{n}"), n, &[]);
            }
        }
        for n in 2..70 {
            store
                .save_detail(
                    "s",
                    "",
                    &detail(
                        &format!("t{n}"),
                        0,
                        Kind::Thinking,
                        &"y".repeat(MAX_TEXT_BYTES),
                    ),
                )
                .await
                .unwrap();
        }
        let count: i64 = {
            let db = store.conn.lock().unwrap();
            db.query_row(
                "SELECT COUNT(*) FROM preview_details WHERE session='s'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(count, 2 + 68);
    }

    #[tokio::test]
    async fn strips_image_raster_when_saving_detail() {
        let (_dir, store, _path) = setup().await;
        {
            let db = store.conn.lock().unwrap();
            add_turn(&db, "s", "t1", 0, &[tool(0, 0)]);
        }
        let raster: crate::raster::Raster = serde_json::from_str(
            r#"{"width":1,"height":1,"thumb_width":1,"thumb_height":1,"rgb":"AAAA"}"#,
        )
        .unwrap();
        let mut row = detail("t1", 0, Kind::Result(0), "image");
        row.preview = Some(Preview::Image {
            raster: Some(raster),
            mime: "image/png".into(),
            bytes: 100,
        });
        store.save_detail("s", "", &row).await.unwrap();
        let rows = store
            .history_details("s", None, &["t1".into()], None)
            .await
            .unwrap();
        let Some(Preview::Image {
            raster,
            mime,
            bytes,
        }) = &rows[0].preview
        else {
            panic!("image preview lost");
        };
        assert!(raster.is_none());
        assert_eq!(mime, "image/png");
        assert_eq!(*bytes, 100);
        let raw: String = {
            let db = store.conn.lock().unwrap();
            db.query_row(
                "SELECT payload FROM preview_details WHERE session='s'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert!(!raw.contains("rgb"));
    }

    #[tokio::test]
    async fn history_filters_branch_partial_tools_and_focus() {
        let (_dir, store, _path) = setup().await;
        let steps = vec![tool(0, 0), tool(1, 6)];
        {
            let db = store.conn.lock().unwrap();
            add_turn(&db, "s", "t1", 0, &steps);
            add_turn(&db, "s", "t2", 1, &steps);
            db.execute(
                "UPDATE turns SET output='0123456789',
                    guidance='[{\"id\":\"g\",\"prompt\":\"next\",\"at\":{\"offset\":5,\"seq\":1}}]'
                 WHERE session='s' AND id='t1'",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO parents(session,id,node) VALUES('s','t1','')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT OR REPLACE INTO heads(session,node) VALUES('s','t1:p0')",
                [],
            )
            .unwrap();
        }
        store
            .save_detail("s", "", &detail("t1", 4, Kind::Thinking, "kept"))
            .await
            .unwrap();
        store
            .save_detail("s", "", &detail("t1", 5, Kind::Thinking, "cut"))
            .await
            .unwrap();
        store
            .save_detail("s", "", &detail("t1", 1, Kind::Call(0), "call0"))
            .await
            .unwrap();
        store
            .save_detail("s", "", &detail("t1", 3, Kind::Result(0), "result0"))
            .await
            .unwrap();
        store
            .save_detail("s", "", &detail("t1", 2, Kind::Call(1), "call1-cut"))
            .await
            .unwrap();
        store
            .save_detail("s", "", &detail("t2", 0, Kind::Thinking, "off-branch"))
            .await
            .unwrap();
        store
            .save_detail("s", "worker-1", &detail("w1", 0, Kind::Call(0), "c"))
            .await
            .unwrap();
        store
            .save_detail("s", "worker-1", &detail("w1", 1, Kind::Result(0), "r"))
            .await
            .unwrap();

        let history = store
            .history_details("s", None, &["t1".into(), "t2".into()], None)
            .await
            .unwrap();
        let texts: Vec<_> = history.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(texts, ["kept", "call0", "result0"]);

        // Partial turns and off-branch turns are filtered for main history.
        assert_eq!(
            store
                .history_details("s", None, &["t2".into()], None)
                .await
                .unwrap()
                .len(),
            0
        );
        let thoughts = store.stored_thoughts("s").await.unwrap();
        assert_eq!(thoughts.len(), 1);
        assert_eq!(thoughts[0].text, "kept");

        // Call/Result focus returns the pair at the same index.
        let pair = store
            .history_details("s", None, &["t1".into()], Some(&Kind::Call(0)))
            .await
            .unwrap();
        assert_eq!(
            pair.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
            ["call0", "result0"]
        );
        let pair = store
            .history_details("s", None, &["t1".into()], Some(&Kind::Result(0)))
            .await
            .unwrap();
        assert_eq!(pair.len(), 2);

        // Worker history is keyed by stable agent/session/turn, not the branch.
        let worker = store
            .history_details(
                "s",
                Some("worker-1"),
                &["w1".into()],
                Some(&Kind::Result(0)),
            )
            .await
            .unwrap();
        assert_eq!(
            worker
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            ["c", "r"]
        );
        assert!(store.history_details("s", None, &[], None).await.is_err());
        assert!(
            store
                .history_details("s", None, &vec!["t1".into(); MAX_TURNS + 1], None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn history_prioritizes_thinking_inside_json_budget() {
        let (_dir, store, _path) = setup().await;
        {
            let db = store.conn.lock().unwrap();
            add_turn(&db, "s", "t1", 0, &[]);
        }
        store
            .save_detail("s", "", &detail("t1", 0, Kind::Thinking, "summary"))
            .await
            .unwrap();
        for n in 0..18 {
            let mut row = detail("t1", n + 1, Kind::Result(0), &"z".repeat(MAX_TEXT_BYTES));
            row.at.seq = n as u64;
            store.save_detail("s", "", &row).await.unwrap();
        }
        let all = store
            .history_details("s", None, &["t1".into()], None)
            .await
            .unwrap();
        assert!(all.iter().any(|row| row.kind == Kind::Thinking));
        assert!(serde_json::to_vec(&all).unwrap().len() <= MAX_HISTORY_JSON);
        assert!(all.len() < 19);
    }

    #[tokio::test]
    async fn migrates_legacy_previews_once_and_cascades_session_delete() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let store = Store::open(path.clone()).await.unwrap();
        store.create("s", "test", None, None, None).await.unwrap();
        {
            let db = store.conn.lock().unwrap();
            add_turn(&db, "s", "t1", 0, &[]);
        }
        let legacy = Connection::open(dir.path().join(LEGACY_FILE)).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE previews(session TEXT, agent TEXT, turn TEXT, saved INTEGER, payload BLOB);",
            )
            .unwrap();
        let rows = serde_json::json!({
            "rows": [detail("t1", 0, Kind::Thinking, "old thought")],
            "child": null,
        });
        legacy
            .execute(
                "INSERT INTO previews VALUES (?1, '', 't1', 1, ?2)",
                params!["s", serde_json::to_vec(&rows).unwrap()],
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO previews VALUES ('ghost', '', 't1', 1, ?1)",
                params![serde_json::to_vec(&rows).unwrap()],
            )
            .unwrap();
        legacy
            .execute(
                "INSERT INTO previews VALUES ('s', '', 't1', 2, ?1)",
                params![b"not json".to_vec()],
            )
            .unwrap();
        drop(legacy);
        {
            let mut db = store.conn.lock().unwrap();
            initialize(&mut db, &path).unwrap();
            initialize(&mut db, &path).unwrap();
        }
        let migrated = store.stored_thoughts("s").await.unwrap();
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated[0].text, "old thought");
        let loaded = store.load_previews("s").await;
        assert_eq!(loaded.rows.len(), 1);
        // Legacy fingerprints were not imported, so child restore stays display-only.
        let mut view = crate::store::feed::View {
            snapshot: crate::protocol::Snapshot {
                choice: None,
                id: "s".into(),
                title: "test".into(),
                seq: 0,
                turns: vec![turn("w")],
            },
            details: Details::default(),
            progress: None,
            task: None,
            started_at_ms: None,
        };
        store.restore_agent_previews("s", "child", &mut view).await;
        assert!(view.details.rows.is_empty());

        store
            .save_detail("s", "", &detail("t1", 1, Kind::Thinking, "new"))
            .await
            .unwrap();
        store
            .save_agent_previews("s", "child", &turn("w"), &Details::default())
            .await;
        let seq = store.load("s").await.unwrap().seq;
        store.delete("s".into(), seq).await.unwrap();
        let db = store.conn.lock().unwrap();
        let count: i64 = db
            .query_row(
                "SELECT (SELECT COUNT(*) FROM preview_details WHERE session='s') +
                        (SELECT COUNT(*) FROM preview_turns WHERE session='s')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn tree_thoughts_keep_all_branches_beyond_live_detail_window() {
        let (_dir, store, _path) = setup().await;
        {
            let db = store.conn.lock().unwrap();
            add_turn(&db, "s", "t1", 0, &[tool(0, 0)]);
            add_turn(&db, "s", "t2", 1, &[]);
            db.execute(
                "INSERT INTO parents(session,id,node) VALUES('s','t1','')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT OR REPLACE INTO heads(session,node) VALUES('s','t1:a')",
                [],
            )
            .unwrap();
        }
        store
            .save_detail("s", "", &detail("t1", 0, Kind::Thinking, "early-thought"))
            .await
            .unwrap();
        store
            .save_detail("s", "", &detail("t2", 0, Kind::Thinking, "branch-thought"))
            .await
            .unwrap();
        for n in 0..12 {
            let mut row = detail("t1", n + 1, Kind::Result(0), &"x".repeat(MAX_TEXT_BYTES));
            row.at.seq = n as u64;
            store.save_detail("s", "", &row).await.unwrap();
        }
        let window = store.load_previews("s").await;
        assert!(!window.rows.iter().any(|row| row.text == "early-thought"));
        let all = store.tree_thoughts("s").await.unwrap();
        assert_eq!(
            all.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
            ["early-thought", "branch-thought"]
        );
    }
}
