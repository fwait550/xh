//! The turn projection and replay log advance in the same SQLite transaction.
//! Only the service holding the profile lock may open this store.
pub(crate) mod approval;
pub(crate) mod archive;
pub(crate) mod compaction;
pub(crate) mod execution;
pub(crate) mod feed;
mod previews;
pub(crate) mod roster;
mod transfer;
mod tree;
pub(crate) mod work;
use crate::protocol::{
    Change, Choice, Event, ImageData, MAX_TURNS, NewSession, Route, Snapshot, Status, Summary,
    Turn, Workspace,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::sync::{Semaphore, watch};

const RETAIN_EVENTS: u64 = 512;
const SCHEMA_VERSION: u32 = 4;
const READER_POOL_SIZE: usize = 4;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA wal_autocheckpoint=64;
PRAGMA journal_size_limit=262144;
PRAGMA synchronous=FULL;
PRAGMA foreign_keys=ON;
PRAGMA temp_store=MEMORY;
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY, title TEXT NOT NULL, seq INTEGER NOT NULL DEFAULT 0,
    activity INTEGER NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS agents (
    session TEXT NOT NULL REFERENCES sessions(id), name TEXT NOT NULL,
    agent_id TEXT NOT NULL UNIQUE, profile TEXT NOT NULL, history TEXT NOT NULL DEFAULT '[]',
    handoff TEXT, PRIMARY KEY(session,name)
);
CREATE TABLE IF NOT EXISTS agent_turns (
    agent_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    turn_id TEXT NOT NULL,
    prompt TEXT NOT NULL,
    output TEXT NOT NULL,
    guidance TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY(agent_id, ordinal),
    UNIQUE(agent_id, turn_id)
);
CREATE TABLE IF NOT EXISTS session_routes (
    session TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    route TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS session_choices (
    session TEXT PRIMARY KEY REFERENCES sessions(id), choice TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS session_directories (
    session TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE, directory TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS session_workspaces (
    session TEXT PRIMARY KEY REFERENCES sessions(id), workspace TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS turns (
    session TEXT NOT NULL REFERENCES sessions(id), id TEXT NOT NULL,
    ordinal INTEGER NOT NULL, prompt TEXT NOT NULL, output TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL CHECK(status IN ('queued','running','completed','cancelled','interrupted')),
    error TEXT, choice TEXT, tools TEXT NOT NULL DEFAULT '[]',
    guidance TEXT NOT NULL DEFAULT '[]', context_tokens INTEGER,
    max_requests INTEGER, stats TEXT, agent TEXT,
    PRIMARY KEY(session,id), UNIQUE(session,ordinal)
);
CREATE UNIQUE INDEX IF NOT EXISTS one_running ON turns(session) WHERE status='running';
CREATE INDEX IF NOT EXISTS queue ON turns(session,ordinal) WHERE status='queued';
CREATE TABLE IF NOT EXISTS input_receipts (
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, id TEXT NOT NULL,
    operation TEXT NOT NULL, PRIMARY KEY(session,id)
);
CREATE TABLE IF NOT EXISTS pending_images (
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, turn TEXT NOT NULL,
    ordinal INTEGER NOT NULL, mime TEXT NOT NULL, bytes BLOB NOT NULL,
    PRIMARY KEY(session,turn,ordinal)
);
CREATE TABLE IF NOT EXISTS turn_images (
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, turn TEXT NOT NULL,
    count INTEGER NOT NULL, PRIMARY KEY(session,turn)
);
CREATE TABLE IF NOT EXISTS turn_image_digests (
    session TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, turn TEXT NOT NULL,
    digest BLOB NOT NULL, PRIMARY KEY(session,turn)
);
CREATE TABLE IF NOT EXISTS events (
    session TEXT NOT NULL REFERENCES sessions(id), seq INTEGER NOT NULL,
    payload TEXT NOT NULL, PRIMARY KEY(session,seq)
);
CREATE TABLE IF NOT EXISTS web_drafts (
    session TEXT NOT NULL, device TEXT NOT NULL, name TEXT NOT NULL,
    body TEXT NOT NULL, revision INTEGER NOT NULL, updated INTEGER NOT NULL,
    PRIMARY KEY(session, device)
);";

#[derive(Clone)]
pub(super) struct StagedDraft {
    pub title: String,
    pub seq: u64,
    pub route: Option<Route>,
    pub workspace: Option<Workspace>,
    pub directory: Option<PathBuf>,
    pub choice: Option<Choice>,
}

impl StagedDraft {
    pub(super) fn from_init(init: NewSession) -> Self {
        Self {
            title: init.title,
            seq: 0,
            route: init.route,
            workspace: init.workspace,
            directory: init.directory,
            choice: init.choice,
        }
    }
}

pub(super) type DraftMap = RwLock<HashMap<String, StagedDraft>>;

struct ReaderPool {
    path: PathBuf,
    permits: Arc<Semaphore>,
    idle: Mutex<Vec<Connection>>,
}

impl ReaderPool {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            permits: Arc::new(Semaphore::new(READER_POOL_SIZE)),
            idle: Mutex::new(Vec::new()),
        }
    }

    fn open_connection(path: &Path) -> Result<Connection> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .context("cannot open read-only session database")?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA query_only=ON;")?;
        Ok(conn)
    }

    async fn read<T: Send + 'static>(
        self: &Arc<Self>,
        op: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("database reader pool closed"))?;
        let pool = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let conn = {
                let mut idle = pool
                    .idle
                    .lock()
                    .map_err(|_| anyhow!("database reader pool failed"))?;
                idle.pop()
            };
            let conn = match conn {
                Some(conn) => conn,
                None => Self::open_connection(&pool.path)?,
            };
            let result = op(&conn);
            if let Ok(mut idle) = pool.idle.lock() {
                idle.push(conn);
            }
            drop(_permit);
            result
        })
        .await?
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    pub(super) conn: Arc<Mutex<Connection>>,
    readers: Option<Arc<ReaderPool>>,
    pub(super) drafts: Arc<DraftMap>,
    pub list_changes: watch::Sender<()>,
    archive_dir: Option<PathBuf>,
}

impl Store {
    pub(crate) fn archive_dir(&self) -> Option<&Path> {
        self.archive_dir.as_deref()
    }

    pub async fn open(path: PathBuf) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let is_memory = path == Path::new(":memory:");
            let archive_dir = (!is_memory)
                .then(|| {
                    path.parent().map(|parent| {
                        if parent.as_os_str().is_empty() {
                            PathBuf::from(".")
                        } else {
                            parent.to_path_buf()
                        }
                    })
                })
                .flatten();
            let mut conn = Connection::open(&path).context("cannot open session database")?;
            conn.busy_timeout(BUSY_TIMEOUT)?;
            conn.execute_batch(SCHEMA)?;
            conn.execute_batch(tree::SCHEMA)?;
            conn.execute_batch(compaction::SCHEMA)?;
            conn.execute_batch(work::SCHEMA)?;
            conn.execute_batch(execution::SCHEMA)?;
            previews::ensure_schema(&conn)?;
            let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if version < 1 {
                // Legacy session_models rows are pre-provider route bindings and must
                // not pin old sessions; current route bindings live in session_routes.
                conn.execute_batch("DROP TABLE IF EXISTS session_models")?;
                for (table, name, definition) in [
                    ("turns", "guidance", "TEXT NOT NULL DEFAULT '[]'"),
                    ("turns", "error", "TEXT"),
                    ("turns", "context_tokens", "INTEGER"),
                    ("turns", "choice", "TEXT"),
                    ("turns", "tools", "TEXT NOT NULL DEFAULT '[]'"),
                    ("turns", "max_requests", "INTEGER"),
                    ("turns", "stats", "TEXT"),
                    ("agents", "handoff", "TEXT"),
                ] {
                    if !conn.query_row(
                        &format!(
                            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1)"
                        ),
                        [name],
                        |row| row.get::<_, bool>(0),
                    )? {
                        conn.execute(
                            &format!("ALTER TABLE {table} ADD COLUMN {name} {definition}"),
                            [],
                        )?;
                    }
                }
                previews::initialize(&mut conn, &path)?;
                if let Some(dir) = archive_dir.as_deref() {
                    import_legacy_web_drafts(&mut conn, dir)?;
                }
            }
            if version < 2 {
                if !conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('turns') WHERE name='agent')",
                    [],
                    |row| row.get::<_, bool>(0),
                )? {
                    conn.execute("ALTER TABLE turns ADD COLUMN agent TEXT", [])?;
                }
                let legacy: Vec<(String, String)> = {
                    let mut stmt = conn.prepare(
                        "SELECT agent_id, history FROM agents WHERE history != '[]' AND history != ''",
                    )?;
                    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                };
                if !legacy.is_empty() {
                    let tx = conn.transaction()?;
                    for (agent_id, history) in legacy {
                        if let Ok(turns) = serde_json::from_str::<Vec<(String, String)>>(&history) {
                            for (ordinal, (prompt, output)) in turns.into_iter().enumerate() {
                                tx.execute(
                                    "INSERT OR IGNORE INTO agent_turns
                                        (agent_id, ordinal, turn_id, prompt, output, guidance)
                                     VALUES (?1, ?2, ?3, ?4, ?5, '[]')",
                                    params![
                                        agent_id,
                                        ordinal as i64,
                                        format!("{agent_id}-{ordinal}"),
                                        prompt,
                                        output
                                    ],
                                )?;
                            }
                            tx.execute(
                                "UPDATE agents SET history='[]' WHERE agent_id=?1",
                                [&agent_id],
                            )?;
                        }
                    }
                    tx.commit()?;
                }
            }
            if version < 3 {
                let tx = conn.transaction()?;
                tx.execute_batch(
                    "ALTER TABLE agents ADD COLUMN archived_name TEXT;
                     ALTER TABLE agent_work ADD COLUMN started_at_ms INTEGER;
                     ALTER TABLE agent_work ADD COLUMN elapsed_ms INTEGER;",
                )?;
                tx.pragma_update(None, "user_version", 3)?;
                tx.commit()?;
            }
            if version < 4 {
                let tx = conn.transaction()?;
                tx.execute_batch(compaction::IMPORT_MARKERS)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
            }
            if !is_memory {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            }
            let readers = (!is_memory).then(|| Arc::new(ReaderPool::new(path)));
            Ok(Self {
                conn: Arc::new(Mutex::new(conn)),
                readers,
                drafts: Arc::new(RwLock::new(HashMap::new())),
                list_changes: watch::channel(()).0,
                archive_dir,
            })
        })
        .await?
    }

    /// Both halves use partial indexes, regardless of how much history is saved.
    pub async fn unfinished(&self) -> Result<Vec<String>> {
        self.read(|db| {
            let mut stmt = db.prepare(
                "SELECT session FROM turns WHERE status='running'
                 UNION SELECT session FROM turns WHERE status='queued'",
            )?;
            Ok(stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut db = conn.lock().map_err(|_| anyhow!("database worker failed"))?;
            op(&mut db)
        })
        .await?
    }

    pub(crate) async fn read<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if let Some(readers) = &self.readers {
            readers.read(op).await
        } else {
            let conn = self.conn.clone();
            tokio::task::spawn_blocking(move || {
                let db = conn.lock().map_err(|_| anyhow!("database worker failed"))?;
                op(&db)
            })
            .await?
        }
    }

    pub async fn start(&self, init: NewSession) -> Result<()> {
        let drafts = self.drafts.clone();
        self.run(move |db| {
            if let Some(dir) = &init.directory {
                dir.to_str().context("invalid directory")?;
            }
            let exists: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [&init.session],
                |row| row.get(0),
            )?;
            let mut map = drafts.write().unwrap();
            ensure!(
                !exists && !map.contains_key(&init.session),
                "session ID already in use"
            );
            let id = init.session.clone();
            map.insert(id, StagedDraft::from_init(init));
            Ok(())
        })
        .await
    }

    /// Only the last viewer may release an unsubmitted chat. Saved rows are untouched.
    pub async fn discard_draft(&self, session: String) -> Result<bool> {
        let drafts = self.drafts.clone();
        self.run(move |_db| Ok(drafts.write().unwrap().remove(&session).is_some()))
            .await
    }

    /// A caller that explicitly asks for a detached ID can reuse it after restart.
    pub async fn reserve(&self, init: NewSession) -> Result<()> {
        let drafts = self.drafts.clone();
        self.run(move |db| {
            if drafts.read().unwrap().contains_key(&init.session) {
                bail!("session already exists with different settings");
            }
            let tx = db.transaction()?;
            let id = &init.session;
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [id],
                |row| row.get(0),
            )?;
            if exists {
                ensure!(
                    header(&tx, &drafts, id)?.0 == init.title
                        && read_route(&tx, &drafts, id)? == init.route
                        && read_workspace(&tx, &drafts, id)? == init.workspace
                        && read_directory(&tx, &drafts, id)? == init.directory,
                    "session already exists with different settings"
                );
                return Ok(());
            }
            let id = init.session.clone();
            let staged = StagedDraft::from_init(init);
            insert_session(&tx, &id, &staged)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    #[cfg(test)]
    pub async fn create(
        &self,
        id: &str,
        title: &str,
        route: Option<&Route>,
        workspace: Option<Workspace>,
        directory: Option<PathBuf>,
    ) -> Result<()> {
        self.reserve(NewSession {
            session: id.into(),
            title: title.into(),
            route: route.cloned(),
            workspace,
            directory,
            choice: None,
        })
        .await
    }

    pub async fn binding(
        &self,
        id: &str,
    ) -> Result<(Option<Route>, Option<Workspace>, Option<PathBuf>)> {
        let id = id.to_owned();
        let drafts = self.drafts.clone();
        self.read(move |db| {
            let workspace = read_workspace(db, &drafts, &id)?;
            let directory = if workspace.is_none() {
                read_directory(db, &drafts, &id)?
            } else {
                None
            };
            Ok((read_route(db, &drafts, &id)?, workspace, directory))
        })
        .await
    }

    pub async fn list(&self, preview: bool) -> Result<Vec<Summary>> {
        // Project identity comes from the creating client, never the daemon's cwd.
        // Old tool sessions already recorded their directory in the workspace.
        self.read(move |db| {
            let mut stmt = db.prepare_cached(
                "SELECT s.id,
                 CASE WHEN ?1 AND s.title=?2 THEN coalesce(
                    (SELECT substr(prompt,1,160) FROM turns WHERE session=s.id ORDER BY ordinal LIMIT 1), s.title)
                 ELSE s.title END, s.seq,
                 (SELECT id FROM turns WHERE session=s.id AND status='running'),
                 (SELECT count(*) FROM turns WHERE session=s.id AND status='queued'),
                 coalesce(json_extract(w.workspace,'$.root'),d.directory)
                 FROM sessions s
                 LEFT JOIN session_workspaces w ON w.session=s.id
                 LEFT JOIN session_directories d ON d.session=s.id
                 WHERE EXISTS (SELECT 1 FROM turns WHERE session=s.id)
                 ORDER BY s.activity DESC",
            )?;
            let rows=stmt.query_map(params![preview,crate::protocol::DEFAULT_TITLE],|r| {
                Ok(Summary {
                    id:r.get(0)?,
                    title:r.get(1)?,
                    seq:r.get(2)?,
                    running:r.get(3)?,
                    queued:r.get(4)?,
                    connected:0,
                    directory:r.get::<_,Option<String>>(5)?.map(PathBuf::from),
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        }).await
    }

    pub async fn delete(&self, session: String, seq: u64) -> Result<()> {
        let archive_session = session.clone();
        let drafts = self.drafts.clone();
        self.run(move |db| {
            let tx = db.transaction()?;
            ensure!(
                header(&tx, &drafts, &session)?.1 == seq,
                "Session changed. Select it again to delete."
            );
            let busy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM turns
                    WHERE session=? AND status IN ('queued','running'))",
                [&session],
                |row| row.get(0),
            )?;
            ensure!(!busy, "Session has running or queued work");
            // Existing databases predate cascading foreign keys. Delete children
            // in dependency order, including every branch, in one transaction.
            tx.execute(
                "DELETE FROM agent_turns WHERE agent_id IN (SELECT agent_id FROM agents WHERE session=?1)",
                [&session],
            )?;
            for table in [
                "pending_images",
                "turn_images",
                "turn_image_digests",
                "parents",
                "heads",
                "events",
                "preview_details",
                "preview_turns",
                "turn_executions",
                "turns",
                "compactions",
                "agents",
                "session_choices",
                "session_routes",
                "session_workspaces",
                "web_drafts",
            ] {
                tx.execute(&format!("DELETE FROM {table} WHERE session=?"), [&session])?;
            }
            let deleted = tx.execute("DELETE FROM sessions WHERE id=?", [&session])?;
            ensure!(deleted == 1, "session not found");
            tx.commit()?;
            Ok(())
        })
        .await?;
        if let Some(dir) = self.archive_dir() {
            archive::delete_session(dir, &archive_session).await;
        }
        Ok(())
    }

    pub async fn guided(&self, session: &str, id: &str, prompt: &str) -> Result<bool> {
        let args = [session.to_owned(), id.to_owned(), prompt.to_owned()];
        self.read(move|db|Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM input_receipts r JOIN turns t ON t.session=r.session AND t.id=substr(r.operation,7), json_each(t.guidance) g WHERE r.session=?1 AND r.id=?2 AND r.operation LIKE 'steer:%' AND json_extract(g.value,'$.id')=?2 AND json_extract(g.value,'$.prompt')=?3)",args,|r|r.get(0))?)).await
    }
    pub async fn withdrawn(&self, session: &str, id: &str, operation: &str) -> Result<bool> {
        let args = [session.to_owned(), id.to_owned(), operation.to_owned()];
        self.read(move |db|Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM input_receipts WHERE session=? AND id=? AND operation=?)",args,|r|r.get(0))?)).await
    }

    pub async fn input_receipt(&self, session: &str, id: &str) -> Result<Option<String>> {
        let (session, id) = (session.to_owned(), id.to_owned());
        self.read(move |db| {
            Ok(db
                .query_row(
                    "SELECT operation FROM input_receipts WHERE session=? AND id=?",
                    params![session, id],
                    |r| r.get(0),
                )
                .optional()?)
        })
        .await
    }

    pub async fn record_input_receipt(
        &self,
        session: &str,
        id: &str,
        operation: &str,
    ) -> Result<()> {
        let (session, id, operation) = (session.to_owned(), id.to_owned(), operation.to_owned());
        self.run(move |db| {
            db.execute(
                "INSERT OR IGNORE INTO input_receipts(session,id,operation) VALUES (?,?,?)",
                params![session, id, operation],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn load(&self, session: &str) -> Result<Snapshot> {
        let id = session.to_owned();
        let drafts = self.drafts.clone();
        self.read(move |db| snapshot(db, &drafts, id)).await
    }

    pub async fn turn(&self, session: &str, id: &str) -> Result<Option<Turn>> {
        let (session, id) = (session.to_owned(), id.to_owned());
        self.read(move |db| {
            Ok(db
                .query_row(
                    "SELECT id,prompt,output,status,error,tools,choice,context_tokens,guidance,max_requests,stats,agent FROM turns WHERE session=?1 AND id=?2",
                    params![session, id],
                    read_turn,
                )
                .optional()?)
        })
        .await
    }

    pub async fn history(&self, session: &str, before: Option<&str>) -> Result<Vec<Turn>> {
        let (session, before) = (session.to_owned(), before.map(str::to_owned));
        let drafts = self.drafts.clone();
        self.read(move |db| {
            header(db, &drafts, &session)?;
            page(db, &session, before.as_deref())
        })
        .await
    }

    pub async fn agent_history(
        &self,
        session: &str,
        agent: &str,
        before: Option<&str>,
    ) -> Result<Vec<Turn>> {
        let (session, agent, before) = (
            session.to_owned(),
            agent.to_owned(),
            before.map(str::to_owned),
        );
        let drafts = self.drafts.clone();
        self.read(move |db| {
            header(db, &drafts, &session)?;
            let agent_id: String = db
                .query_row(
                    "SELECT agent_id FROM agents WHERE session=?1 AND (agent_id=?2 OR name=?2)",
                    params![&session, &agent],
                    |r| r.get(0),
                )
                .optional()?
                .context("agent not found")?;
            let end: i64 = match before.as_deref() {
                None => i64::MAX,
                Some(cursor) => db
                    .query_row(
                        "SELECT ordinal FROM agent_turns WHERE agent_id=?1 AND turn_id=?2",
                        params![&agent_id, cursor],
                        |r| r.get(0),
                    )
                    .optional()?
                    .context("unknown history cursor")?,
            };
            let mut stmt = db.prepare_cached(
                "SELECT turn_id, prompt, output, guidance
                 FROM agent_turns
                 WHERE agent_id=?1 AND ordinal < ?2
                 ORDER BY ordinal DESC
                 LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![&agent_id, end, MAX_TURNS as i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut turns = Vec::with_capacity(rows.len());
            for (id, prompt, output, guidance_json) in rows.into_iter().rev() {
                let guidance = serde_json::from_str(&guidance_json).unwrap_or_default();
                let mut turn = Turn {
                    id,
                    agent: None,
                    prompt,
                    output,
                    status: Status::Completed,
                    steering: false,
                    guidance,
                    context_tokens: None,
                    boundary: None,
                    choice: None,
                    max_requests: None,
                    stats: None,
                    tools: vec![],
                    error: None,
                };
                previews::restore_agent_turn_tools(db, &session, &agent_id, &mut turn)?;
                turns.push(turn);
            }
            Ok(turns)
        })
        .await
    }

    #[cfg(test)]
    pub async fn append(&self, session: &str, event: &Event) -> Result<()> {
        self.append_images(session, event, Vec::new()).await
    }

    #[cfg(test)]
    pub async fn append_images(
        &self,
        session: &str,
        event: &Event,
        images: Vec<(String, Vec<u8>)>,
    ) -> Result<()> {
        self.append_turn(session, event, images, None, None).await
    }

    pub async fn append_turn(
        &self,
        session: &str,
        event: &Event,
        images: Vec<(String, Vec<u8>)>,
        execution: Option<execution::TurnExecution>,
        rebind: Option<Route>,
    ) -> Result<()> {
        let archive_session = session.to_owned();
        let (session, event) = (session.to_owned(), event.clone());
        let drafts = self.drafts.clone();
        let (change, images) = self
            .run(move |db| {
                {
                    let mut map = drafts.write().unwrap();
                    if let Some(draft) = map.get_mut(&session) {
                        match &event.change {
                            Change::ToolsChanged { workspace } => {
                                ensure!(draft.seq + 1 == event.seq, "invalid event sequence");
                                draft.seq = event.seq;
                                draft.workspace = Some(workspace.clone());
                                draft.directory = None;
                                return Ok((event.change, images));
                            }
                            Change::Selected { choice } => {
                                ensure!(draft.seq + 1 == event.seq, "invalid event sequence");
                                draft.seq = event.seq;
                                draft.choice = Some(choice.clone());
                                if rebind.is_some() {
                                    draft.route = rebind;
                                }
                                return Ok((event.change, images));
                            }
                            _ => (),
                        }
                    }
                }
                let staged = if matches!(event.change, Change::Queued { .. }) {
                    drafts.read().unwrap().get(&session).cloned()
                } else {
                    None
                };
                let tx = db.transaction()?;
                if let Some(draft) = &staged {
                    insert_session(&tx, &session, draft)?;
                }
                persist(&tx, &session, &event, &images)?;
                if let Some(route) = rebind {
                    tx.execute(
                        "INSERT INTO session_routes(session,route) VALUES (?1,?2)
                         ON CONFLICT(session) DO UPDATE SET route=excluded.route",
                        params![session, serde_json::to_string(&route)?],
                    )?;
                }
                if let (Some(execution), Change::Finished { id, status, .. }) =
                    (execution.as_ref(), &event.change)
                    && status.is_finished()
                {
                    execution::save(&tx, &session, id, execution)?;
                }
                tx.commit()?;
                if staged.is_some() {
                    drafts.write().unwrap().remove(&session);
                }
                Ok((event.change, images))
            })
            .await?;
        if let Change::Queued { id, .. } = change
            && let Some(dir) = self.archive_dir()
        {
            archive::record_images(dir, &archive_session, &id, &images).await;
        }
        Ok(())
    }

    pub async fn turn_image_digest(&self, session: &str, turn: &str) -> Result<Option<[u8; 32]>> {
        let (session, turn) = (session.to_owned(), turn.to_owned());
        self.read(move |db| {
            let digest: Option<Vec<u8>> = db
                .query_row(
                    "SELECT digest FROM turn_image_digests WHERE session=? AND turn=?",
                    [&session, &turn],
                    |row| row.get(0),
                )
                .optional()?;
            digest
                .map(|bytes| {
                    bytes
                        .try_into()
                        .map_err(|_| anyhow!("invalid image digest"))
                })
                .transpose()
        })
        .await
    }

    pub async fn pending_images(&self, session: &str, turn: &str) -> Result<Vec<ImageData>> {
        let (session, turn) = (session.to_owned(), turn.to_owned());
        let rows = self
            .read(move |db| {
                let mut stmt = db.prepare(
                    "SELECT mime,bytes FROM pending_images WHERE session=? AND turn=? ORDER BY ordinal",
                )?;
                let rows = stmt
                    .query_map([&session, &turn], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        Ok(rows
            .into_iter()
            .map(|(mime, bytes)| ImageData::from_parts(mime, &bytes))
            .collect())
    }

    pub async fn turn_image_count(&self, session: &str, turn: &str) -> Result<usize> {
        let (session, turn) = (session.to_owned(), turn.to_owned());
        self.read(move |db| {
            let count: Option<i64> = db
                .query_row(
                    "SELECT count FROM turn_images WHERE session=? AND turn=?",
                    [&session, &turn],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(count.unwrap_or(0).max(0) as usize)
        })
        .await
    }

    pub async fn replay(&self, session: &str, after: u64) -> Result<Option<Vec<Event>>> {
        let session = session.to_owned();
        let drafts = self.drafts.clone();
        self.read(move |db| {
            let (_, seq) = header(db, &drafts, &session)?;
            if after > seq || seq - after > RETAIN_EVENTS {
                return Ok(None);
            }
            let mut stmt = db.prepare(
                "SELECT seq,payload FROM events WHERE session=?1 AND seq>?2 ORDER BY seq",
            )?;
            let mut rows = stmt.query(params![session, after])?;
            let mut events = Vec::new();
            while let Some(row) = rows.next()? {
                let next: u64 = row.get(0)?;
                if next != after + events.len() as u64 + 1 {
                    return Ok(None);
                }
                events.push(Event {
                    seq: next,
                    change: serde_json::from_str(&row.get::<_, String>(1)?)?,
                });
            }
            Ok((events.len() as u64 == seq - after).then_some(events))
        })
        .await
    }
}

fn snapshot(db: &Connection, drafts: &DraftMap, id: String) -> Result<Snapshot> {
    let (title, seq) = header(db, drafts, &id)?;
    let turns = page(db, &id, None)?;
    let saved: Option<String> = db
        .query_row(
            "SELECT choice FROM session_choices WHERE session=?1",
            [&id],
            |r| r.get(0),
        )
        .optional()?;
    let choice = match saved {
        Some(s) => Some(serde_json::from_str::<Choice>(&s)?),
        None => drafts
            .read()
            .unwrap()
            .get(&id)
            .and_then(|d| d.choice.clone()),
    };
    Ok(Snapshot {
        choice,
        id,
        title,
        seq,
        turns,
    })
}

fn read_directory(db: &Connection, drafts: &DraftMap, session: &str) -> Result<Option<PathBuf>> {
    let dir: Option<String> = db
        .query_row(
            "SELECT directory FROM session_directories WHERE session=?1",
            [session],
            |row| row.get(0),
        )
        .optional()?;
    match dir {
        Some(dir) => Ok(Some(PathBuf::from(dir))),
        None => Ok(drafts
            .read()
            .unwrap()
            .get(session)
            .and_then(|d| d.directory.clone())),
    }
}

fn read_workspace(db: &Connection, drafts: &DraftMap, session: &str) -> Result<Option<Workspace>> {
    let row: Option<String> = db
        .query_row(
            "SELECT workspace FROM session_workspaces WHERE session=?1",
            [session],
            |r| r.get(0),
        )
        .optional()?;
    match row {
        Some(json) => Ok(Some(
            serde_json::from_str(&json).context("invalid stored workspace")?,
        )),
        None => Ok(drafts
            .read()
            .unwrap()
            .get(session)
            .and_then(|d| d.workspace.clone())),
    }
}

fn read_route(db: &Connection, drafts: &DraftMap, session: &str) -> Result<Option<Route>> {
    let value: Option<String> = db
        .query_row(
            "SELECT route FROM session_routes WHERE session=?1",
            [session],
            |row| row.get(0),
        )
        .optional()?;
    match value {
        Some(json) => Ok(Some(
            serde_json::from_str(&json).context("invalid session route")?,
        )),
        None => Ok(drafts
            .read()
            .unwrap()
            .get(session)
            .and_then(|d| d.route.clone())),
    }
}

fn header(db: &Connection, drafts: &DraftMap, session: &str) -> Result<(String, u64)> {
    if let Some(row) = db
        .query_row(
            "SELECT title,seq FROM sessions WHERE id=?1",
            [session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
    {
        return Ok(row);
    }
    drafts
        .read()
        .unwrap()
        .get(session)
        .map(|d| (d.title.clone(), d.seq))
        .context("session not found")
}

fn page(db: &Connection, session: &str, before: Option<&str>) -> Result<Vec<Turn>> {
    if let Some(active) = tree::page(db, session, before)? {
        return Ok(active);
    }
    let end: i64 = match before {
        None => i64::MAX,
        Some(id) => db
            .query_row(
                "SELECT ordinal FROM turns WHERE session=?1 AND id=?2",
                [session, id],
                |r| r.get(0),
            )
            .optional()?
            .context("unknown history cursor")?,
    };
    let mut stmt = db.prepare("SELECT id,prompt,output,status,error,tools,choice,context_tokens,guidance,max_requests,stats,agent FROM turns WHERE session=?1 AND ordinal<?2 ORDER BY ordinal DESC LIMIT ?3")?;
    let mut turns: Vec<_> = stmt
        .query_map(params![session, end, MAX_TURNS], read_turn)?
        .collect::<rusqlite::Result<_>>()?;
    turns.reverse();
    Ok(turns)
}

fn read_turn(r: &Row<'_>) -> rusqlite::Result<Turn> {
    let status = match r.get::<_, String>(3)?.as_str() {
        "queued" => Status::Queued,
        "running" => Status::Running,
        "completed" => Status::Completed,
        "cancelled" => Status::Cancelled,
        "interrupted" => Status::Interrupted,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let mut turn = Turn {
        guidance: serde_json::from_str(&r.get::<_, String>(8)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(e))
        })?,
        boundary: None,
        context_tokens: r.get(7)?,
        choice: r
            .get::<_, Option<String>>(6)?
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?,
        max_requests: r.get(9)?,
        stats: r
            .get::<_, Option<String>>(10)?
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    10,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?,
        id: r.get(0)?,
        agent: r.get(11)?,
        prompt: r.get(1)?,
        output: r.get(2)?,
        status,
        steering: false,
        error: r.get(4)?,
        tools: serde_json::from_str(&r.get::<_, String>(5)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e))
        })?,
    };
    turn.close_tools();
    Ok(turn)
}

// Persist a session header and its latest local settings into SQLite.
// A subscriber missing any pre-message events falls back to a full snapshot.
pub(super) fn insert_session(
    tx: &rusqlite::Transaction<'_>,
    session: &str,
    draft: &StagedDraft,
) -> Result<()> {
    tx.execute(
        "INSERT INTO sessions(id,title,seq,activity)
         VALUES (?1,?2,?3,(SELECT coalesce(max(activity),0)+1 FROM sessions))",
        params![session, draft.title, draft.seq],
    )?;
    if let Some(route) = &draft.route {
        tx.execute(
            "INSERT INTO session_routes(session,route) VALUES (?1,?2)",
            params![session, serde_json::to_string(route)?],
        )?;
    }
    if let Some(workspace) = &draft.workspace {
        tx.execute(
            "INSERT INTO session_workspaces(session,workspace) VALUES (?1,?2)",
            params![session, serde_json::to_string(workspace)?],
        )?;
    }
    if let Some(directory) = &draft.directory {
        tx.execute(
            "INSERT INTO session_directories(session,directory) VALUES (?1,?2)",
            params![session, directory.to_str().context("invalid directory")?],
        )?;
    }
    if let Some(choice) = &draft.choice {
        tx.execute(
            "INSERT INTO session_choices(session,choice) VALUES (?1,?2)",
            params![session, serde_json::to_string(choice)?],
        )?;
    }
    Ok(())
}

fn import_legacy_web_drafts(conn: &mut Connection, dir: &Path) -> Result<()> {
    let legacy_path = dir.join("web-drafts.sqlite3");
    if !legacy_path.is_file() {
        return Ok(());
    }
    let rows: Vec<(String, String, String, String, i64, i64)> = {
        let Ok(legacy) =
            Connection::open_with_flags(&legacy_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            return Ok(());
        };
        let _ = legacy.busy_timeout(Duration::from_millis(750));
        let has_table: bool = match legacy.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='drafts')",
            [],
            |row| row.get(0),
        ) {
            Ok(value) => value,
            Err(_) => return Ok(()),
        };
        if !has_table {
            Vec::new()
        } else {
            let Ok(mut stmt) =
                legacy.prepare("SELECT session, device, name, body, revision, updated FROM drafts")
            else {
                return Ok(());
            };
            let Ok(mapped) = stmt.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            }) else {
                return Ok(());
            };
            mapped.filter_map(rusqlite::Result::ok).collect()
        }
    };
    if !rows.is_empty() {
        let tx = conn.transaction()?;
        for (session, device, name, body, revision, updated) in rows {
            tx.execute(
                "INSERT OR IGNORE INTO web_drafts(session, device, name, body, revision, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![session, device, name, body, revision, updated],
            )?;
        }
        tx.commit()?;
    }
    for name in [
        "web-drafts.sqlite3",
        "web-drafts.sqlite3-wal",
        "web-drafts.sqlite3-shm",
    ] {
        let _ = std::fs::remove_file(dir.join(name));
    }
    Ok(())
}

pub(crate) fn image_digest(images: &[(String, Vec<u8>)]) -> [u8; 32] {
    let mut ctx = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
    ctx.update(&(images.len() as u64).to_le_bytes());
    for (mime, bytes) in images {
        ctx.update(&(mime.len() as u64).to_le_bytes());
        ctx.update(mime.as_bytes());
        ctx.update(&(bytes.len() as u64).to_le_bytes());
        ctx.update(bytes);
    }
    let digest = ctx.finish();
    let mut out = [0; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

// Old queued turns only kept raw pending bytes. Hash them before lifecycle
// cleanup removes the payload so retries can still verify the images.
fn backfill_image_digest(db: &Connection, session: &str, id: &str) -> Result<()> {
    let pending = {
        let mut stmt = db.prepare(
            "SELECT mime,bytes FROM pending_images
             WHERE session=?1 AND turn=?2 AND NOT EXISTS (
                 SELECT 1 FROM turn_image_digests WHERE session=?1 AND turn=?2
             ) ORDER BY ordinal",
        )?;
        stmt.query_map([session, id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if pending.is_empty() {
        return Ok(());
    }
    let digest = image_digest(&pending);
    db.execute(
        "INSERT OR IGNORE INTO turn_image_digests(session,turn,digest) VALUES (?,?,?)",
        params![session, id, digest.as_slice()],
    )?;
    Ok(())
}

// A pending turn has no side effects. It can, however, be in the middle of
// a materialized branch. Reconnect the next turn (or the head) atomically.
fn remove_queued(db: &Connection, session: &str, id: &str, operation: &str) -> Result<()> {
    let parent: Option<String> = db
        .query_row(
            "SELECT node FROM parents WHERE session=? AND id=?",
            [session, id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(parent) = parent {
        for sql in [
            "UPDATE parents SET node=?3 WHERE session=?1 AND node=?2",
            "UPDATE heads SET node=?3 WHERE session=?1 AND node=?2",
        ] {
            db.execute(sql, params![session, format!("{id}:a"), parent])?;
        }
        db.execute(
            "DELETE FROM parents WHERE session=? AND id=?",
            [session, id],
        )?;
    }
    db.execute(
        "DELETE FROM pending_images WHERE session=? AND turn=?",
        [session, id],
    )?;
    db.execute(
        "DELETE FROM turn_image_digests WHERE session=? AND turn=?",
        [session, id],
    )?;
    // Keep the expected count with the withdrawal receipt. A retry after a
    // restart must not turn an expired image payload into a plain text draft.

    ensure!(
        db.execute(
            "DELETE FROM turns WHERE session=? AND id=? AND status='queued'",
            [session, id]
        )? == 1,
        "Message is no longer queued"
    );
    db.execute(
        "INSERT INTO input_receipts(session,id,operation) VALUES (?,?,?)",
        [session, id, operation],
    )?;
    Ok(())
}

fn persist(
    db: &rusqlite::Transaction<'_>,
    session: &str,
    event: &Event,
    images: &[(String, Vec<u8>)],
) -> Result<()> {
    let seq = event.seq;
    if let Change::Queued { id, .. } = &event.change {
        let used: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM input_receipts WHERE session=? AND id=?)",
            [session, id],
            |r| r.get(0),
        )?;
        ensure!(!used, "request ID already consumed");
    }
    let updated = db.execute(
        "UPDATE sessions SET seq=?2, activity=(SELECT max(activity)+1 FROM sessions)
         WHERE id=?1 AND seq+1=?2",
        params![session, seq],
    )?;
    ensure!(updated == 1, "invalid event sequence");
    let count = match &event.change {
        Change::ToolsChanged { workspace } => {
            db.execute("DELETE FROM session_directories WHERE session=?", [session])?;
            db.execute(
                "INSERT INTO session_workspaces(session,workspace) VALUES(?1,?2)
                 ON CONFLICT(session) DO UPDATE SET workspace=excluded.workspace",
                params![session, serde_json::to_string(workspace)?],
            )?
        }
        Change::Selected {choice}=>db.execute("INSERT INTO session_choices(session,choice) VALUES(?1,?2) ON CONFLICT(session) DO UPDATE SET choice=excluded.choice", params![session,serde_json::to_string(choice)?])?,
        Change::Queued {
            id,
            agent,
            prompt,
            max_requests,
            ..
        } => {
            let inserted = db.execute(
                "INSERT INTO turns(session,id,ordinal,prompt,status,choice,max_requests,agent)
                 VALUES (?1,?2,?3,?4,'queued',(SELECT choice FROM session_choices WHERE session=?1),?5,?6)",
                params![session, id, seq, prompt, max_requests, agent],
            )?;
            for (ordinal, (mime, bytes)) in images.iter().enumerate() {
                db.execute(
                    "INSERT INTO pending_images(session,turn,ordinal,mime,bytes) VALUES (?,?,?,?,?)",
                    params![session, id, ordinal as i64, mime, bytes.as_slice()],
                )?;
            }
            if !images.is_empty() {
                db.execute(
                    "INSERT INTO turn_images(session,turn,count) VALUES (?,?,?)",
                    params![session, id, images.len() as i64],
                )?;
                let digest = image_digest(images);
                db.execute(
                    "INSERT INTO turn_image_digests(session,turn,digest) VALUES (?,?,?)",
                    params![session, id, digest.as_slice()],
                )?;
            }
            inserted
        }
        Change::Guided{id,input}=>{
            remove_queued(db,session,&input.id,&format!("steer:{id}"))?;
            db.execute(
                "DELETE FROM turn_images WHERE session=? AND turn=?",
                params![session, &input.id],
            )?;
            db.execute("UPDATE turns SET guidance=json_insert(guidance,'$[#]',json(?3)) WHERE session=?1 AND id=?2 AND status='running' AND length(CAST(output AS BLOB))=?4",params![session,id,serde_json::to_string(input)?,input.at.offset])?
        }
        Change::Withdrawn{id,operation}=>{
            remove_queued(db,session,id,operation)?;
            // Remove the queued prompt from replay too. Older cursors take a snapshot.
            db.execute("DELETE FROM events WHERE session=?",[session])?;
            1
        }
        Change::Started { id } => {
            backfill_image_digest(db, session, id)?;
            db.execute(
                "DELETE FROM pending_images WHERE session=? AND turn=?",
                [session, id],
            )?;
            db.execute(
                "DELETE FROM turn_images WHERE session=? AND turn=?",
                [session, id],
            )?;
            db.execute(
                "UPDATE turns SET status='running' WHERE session=?1 AND id=?2 AND status='queued'
             AND ordinal=(SELECT min(ordinal) FROM turns WHERE session=?1 AND status='queued')",
                params![session, id],
            )?
        }
        Change::Usage{id,context_tokens}=>db.execute(
            "UPDATE turns SET context_tokens=?3 WHERE session=?1 AND id=?2 AND status='running'",
            params![session,id,context_tokens],
        )?,
        Change::Delta { id, text } => db.execute(
            "UPDATE turns SET output=output||?3 WHERE session=?1 AND id=?2 AND status='running'",
            params![session, id, text],
        )?,
        Change::Tool { id, step } => {
            let stored: String = db.query_row(
                "SELECT tools FROM turns WHERE session=?1 AND id=?2 AND status='running'",
                params![session, id],
                |r| r.get(0),
            )?;
            let mut steps = serde_json::from_str(&stored)?;
            step.apply(&mut steps)?;
            db.execute(
                "UPDATE turns SET tools=?3 WHERE session=?1 AND id=?2",
                params![session, id, serde_json::to_string(&steps)?],
            )?
        }
        Change::Finished {
            id,
            status,
            error,
            stats,
        } => {
            ensure!(status.is_finished(), "invalid final status");
            work::finish_parent(db, session, id, *status)?;
            backfill_image_digest(db, session, id)?;
            db.execute(
                "DELETE FROM pending_images WHERE session=? AND turn=?",
                [session, id],
            )?;
            db.execute(
                "DELETE FROM turn_images WHERE session=? AND turn=?",
                [session, id],
            )?;
            let stats = stats
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            db.execute("UPDATE turns SET status=?3,error=?4,stats=?5 WHERE session=?1 AND id=?2 AND (status='running' OR (status='queued' AND ?3='cancelled'))",
                params![session,id,status.to_string(),error,stats])?
        }
    };
    ensure!(count == 1, "invalid turn transition");
    db.execute(
        "INSERT INTO events(session,seq,payload) VALUES (?1,?2,?3)",
        params![session, seq, serde_json::to_string(&event.change)?],
    )?;
    if seq > RETAIN_EVENTS {
        db.execute(
            "DELETE FROM events WHERE session=?1 AND seq<=?2",
            params![session, seq - RETAIN_EVENTS],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pending_images_stay_out_of_events_and_clear_at_lifecycle() -> Result<()> {
        let db = Store::open(":memory:".into()).await?;
        db.create("s", "test", None, None, None).await?;
        let image = ImageData::from_bytes(&crate::raster::test_png())?;
        let (mime, bytes) = image.decode()?;
        db.append_images(
            "s",
            &Event {
                seq: 1,
                change: Change::Queued {
                    id: "a".into(),
                    agent: None,
                    prompt: "[Image #1] hi".into(),
                    max_requests: None,
                    steering: false,
                },
            },
            vec![(mime.clone(), bytes.clone())],
        )
        .await?;
        assert_eq!(db.pending_images("s", "a").await?, vec![image.clone()]);
        assert_eq!(db.turn_image_count("s", "a").await?, 1);
        let payloads: Vec<String> = db
            .run(|db| {
                let mut stmt =
                    db.prepare("SELECT payload FROM events WHERE session='s' ORDER BY seq")?;
                let rows = stmt
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(rows)
            })
            .await?;
        assert_eq!(payloads.len(), 1);
        assert!(payloads[0].contains("[Image #1]"));
        assert!(!payloads[0].contains("base64") && !payloads[0].contains(image.data.as_str()));

        db.append(
            "s",
            &Event {
                seq: 2,
                change: Change::Started { id: "a".into() },
            },
        )
        .await?;
        assert!(db.pending_images("s", "a").await?.is_empty());
        assert_eq!(db.turn_image_count("s", "a").await?, 0);

        db.append_images(
            "s",
            &Event {
                seq: 3,
                change: Change::Queued {
                    id: "b".into(),
                    agent: None,
                    prompt: "[Image #1] cancel".into(),
                    max_requests: None,
                    steering: false,
                },
            },
            vec![(mime.clone(), bytes.clone())],
        )
        .await?;
        assert_eq!(db.pending_images("s", "b").await?.len(), 1);
        db.append(
            "s",
            &Event {
                seq: 4,
                change: Change::Finished {
                    id: "b".into(),
                    status: Status::Cancelled,
                    error: None,
                    stats: None,
                },
            },
        )
        .await?;
        assert!(db.pending_images("s", "b").await?.is_empty());
        assert_eq!(db.turn_image_count("s", "b").await?, 0);

        db.append_images(
            "s",
            &Event {
                seq: 5,
                change: Change::Queued {
                    id: "c".into(),
                    agent: None,
                    prompt: "[Image #1] recall".into(),
                    max_requests: None,
                    steering: false,
                },
            },
            vec![(mime, bytes)],
        )
        .await?;
        assert_eq!(db.pending_images("s", "c").await?.len(), 1);
        db.append(
            "s",
            &Event {
                seq: 6,
                change: Change::Withdrawn {
                    id: "c".into(),
                    operation: "op".into(),
                },
            },
        )
        .await?;
        assert!(db.pending_images("s", "c").await?.is_empty());
        assert_eq!(db.turn_image_count("s", "c").await?, 1);
        assert!(db.withdrawn("s", "c", "op").await?);
        assert!(db.turn("s", "c").await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn first_prompt_promotes_only_once_and_failed_writes_preserve_the_draft() -> Result<()> {
        let db = Store::open(":memory:".into()).await?;
        let init = NewSession {
            session: "draft".into(),
            title: "demo".into(),
            directory: Some("/example".into()),
            workspace: None,
            route: Some(Route {
                provider: "lab".into(),
                selected_from: None,
                endpoint: "https://example.org".into(),
                model: "example".into(),
            }),
            choice: None,
        };
        db.start(init.clone()).await?;
        assert!(db.reserve(init.clone()).await.is_err());
        let choice = Choice {
            provider: None,
            model: "example".into(),
            effort: Some("high".into()),
        };
        db.append(
            "draft",
            &Event {
                seq: 1,
                change: Change::Selected {
                    choice: choice.clone(),
                },
            },
        )
        .await?;
        assert!(db.list(true).await?.is_empty());
        assert!(db.replay("draft", 0).await?.is_none());
        let event = Event {
            seq: 2,
            change: Change::Queued {
                id: "first".into(),
                agent: None,
                prompt: "hello".into(),
                max_requests: None,
                steering: false,
            },
        };
        db.run(|db|{
            db.execute_batch("CREATE TRIGGER fail_first BEFORE INSERT ON turns BEGIN SELECT raise(ABORT,'fail'); END;")?;
            Ok(())
        }).await?;
        assert!(db.append("draft", &event).await.is_err());
        db.run(|db| {
            for table in [
                "sessions",
                "session_choices",
                "session_routes",
                "session_directories",
                "turns",
                "events",
            ] {
                assert_eq!(
                    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                        .get::<_, usize>(0))?,
                    0
                );
            }
            db.execute_batch("DROP TRIGGER fail_first")?;
            Ok(())
        })
        .await?;
        assert_eq!(db.load("draft").await?.choice, Some(choice.clone()));
        db.append("draft", &event).await?;
        assert!(!db.discard_draft("draft".into()).await?);
        assert_eq!(
            db.binding("draft").await?,
            (init.route, None, init.directory)
        );
        assert_eq!(db.load("draft").await?.turns[0].choice, Some(choice));
        assert_eq!(db.replay("draft", 1).await?.unwrap().len(), 1);
        assert!(db.replay("draft", 0).await?.is_none());
        assert_eq!(db.list(true).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_session_rolls_back_all_rows_on_failure() -> Result<()> {
        let db = Store::open(":memory:".into()).await?;
        let dir = Some(PathBuf::from("/example"));
        db.create("s", "test", None, None, dir.clone()).await?;
        assert_eq!(db.binding("s").await?, (None, None, dir.clone()));
        assert!(db.create("s", "test", None, None, None).await.is_err());
        db.append(
            "s",
            &Event {
                seq: 1,
                change: Change::Queued {
                    id: "t".into(),
                    agent: None,
                    prompt: "original".into(),
                    max_requests: None,
                    steering: false,
                },
            },
        )
        .await?;
        assert!(db.delete("s".into(), 1).await.is_err());
        db.append(
            "s",
            &Event {
                seq: 2,
                change: Change::Finished {
                    id: "t".into(),
                    status: Status::Cancelled,
                    error: None,
                    stats: None,
                },
            },
        )
        .await?;
        db.run(|db| {
            db.execute_batch(
                "CREATE TRIGGER fail_delete BEFORE DELETE ON sessions
                BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
            )?;
            Ok(())
        })
        .await?;
        assert!(db.delete("s".into(), 2).await.is_err());
        assert_eq!(db.list(false).await?[0].directory, dir);
        assert_eq!(db.load("s").await?.turns[0].prompt, "original");
        assert_eq!(db.replay("s", 0).await?.unwrap().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn tool_progress_survives_replay_and_interruption() -> Result<()> {
        use crate::protocol::{ToolStatus, ToolStep};
        let db = Store::open(":memory:".into()).await?;
        db.create("s", "test", None, None, None).await?;
        let mut view = db.load("s").await?;
        let step = |index, status| Change::Tool {
            id: "a".into(),
            step: ToolStep {
                agent: None,
                at: Default::default(),
                index,
                name: "read".into(),
                status,
            },
        };
        for change in [
            Change::Queued {
                id: "a".into(),
                agent: None,
                prompt: "test".into(),
                max_requests: None,
                steering: false,
            },
            Change::Started { id: "a".into() },
            step(0, ToolStatus::Running),
            step(0, ToolStatus::Done),
            step(1, ToolStatus::Running),
            Change::Finished {
                id: "a".into(),
                status: Status::Interrupted,
                error: None,
                stats: None,
            },
        ] {
            db.append(
                "s",
                &Event {
                    seq: view.seq + 1,
                    change,
                },
            )
            .await?;
            view.apply(&db.replay("s", view.seq).await?.unwrap()[0])?;
            assert_eq!(view, db.load("s").await?);
        }
        assert_eq!(view.turns[0].tools[0].status, ToolStatus::Done);
        assert_eq!(view.turns[0].tools[1].status, ToolStatus::Stopped);
        Ok(())
    }

    #[tokio::test]
    async fn failed_transition_rolls_back_projection_and_sequence() -> Result<()> {
        let db = Store::open(":memory:".into()).await?;
        db.create("s", "shared", None, None, None).await?;
        db.create("s", "shared", None, None, None).await?;
        assert!(db.create("s", "different", None, None, None).await.is_err());
        let event = |seq, change| Event { seq, change };
        let queue = |id: &str| Change::Queued {
            id: id.into(),
            agent: None,
            prompt: "test".into(),
            max_requests: None,
            steering: false,
        };
        let start = |id: &str| Change::Started { id: id.into() };
        db.append("s", &event(1, queue("a"))).await?;
        db.append("s", &event(2, queue("b"))).await?;
        let before = db.load("s").await?;
        for invalid in [
            event(3, queue("a")),
            event(3, start("b")),
            event(4, start("a")),
            event(2, start("a")),
        ] {
            assert!(db.append("s", &invalid).await.is_err());
            assert_eq!(db.load("s").await?, before);
        }
        db.append("s", &event(3, start("a"))).await?;
        assert!(db.append("s", &event(4, start("b"))).await.is_err());
        assert_eq!(db.replay("s", 0).await?.unwrap().len(), 3);
        assert_eq!(db.list(false).await?[0].queued, 1);
        Ok(())
    }

    #[tokio::test]
    async fn replay_cursor_expiry_is_independent_of_history_pagination() -> Result<()> {
        let db = Store::open(":memory:".into()).await?;
        db.create("s", "shared", None, None, None).await?;
        let total = RETAIN_EVENTS + 2;
        for i in 0..total / 2 {
            let id = format!("turn-{i}");
            db.append(
                "s",
                &Event {
                    seq: i * 2 + 1,
                    change: Change::Queued {
                        id: id.clone(),
                        agent: None,
                        prompt: "hi".into(),
                        max_requests: None,
                        steering: false,
                    },
                },
            )
            .await?;
            db.append(
                "s",
                &Event {
                    seq: i * 2 + 2,
                    change: Change::Finished {
                        id,
                        status: Status::Cancelled,
                        error: None,
                        stats: None,
                    },
                },
            )
            .await?;
        }
        assert!(db.replay("s", 1).await?.is_none());
        assert_eq!(
            db.replay("s", 2).await?.unwrap().len() as u64,
            RETAIN_EVENTS
        );
        assert_eq!(db.replay("s", total).await?, Some(vec![]));
        assert!(db.replay("s", u64::MAX).await?.is_none());
        let mut rows = db.load("s").await?.turns;
        assert_eq!(rows.len(), MAX_TURNS);
        let mut count = rows.len();
        while let Some(first) = rows.first() {
            rows = db.history("s", Some(&first.id)).await?;
            count += rows.len();
        }
        assert_eq!(count as u64, total / 2);
        assert!(db.history("s", Some("missing")).await.is_err());
        assert_eq!(
            db.turn("s", "turn-0").await?.unwrap().status,
            Status::Cancelled
        );
        Ok(())
    }

    #[tokio::test]
    async fn turn_budget_and_stats_survive_cancel_interrupt_reopen_and_branching() -> Result<()> {
        use crate::metrics::Stats;
        use crate::protocol::{ToolStatus, ToolStep};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let db = Store::open(path.clone()).await?;
        db.create("s", "test", None, None, None).await?;
        let stats = Box::new(Stats::default());
        let step = |status| Change::Tool {
            id: "a".into(),
            step: ToolStep {
                agent: None,
                at: Default::default(),
                index: 0,
                name: "read".into(),
                status,
            },
        };
        for change in [
            Change::Queued {
                id: "a".into(),
                agent: None,
                prompt: "first".into(),
                max_requests: Some(4),
                steering: false,
            },
            Change::Started { id: "a".into() },
            step(ToolStatus::Running),
            step(ToolStatus::Done),
            Change::Delta {
                id: "a".into(),
                text: "answer".into(),
            },
            Change::Finished {
                id: "a".into(),
                status: Status::Completed,
                error: None,
                stats: Some(stats.clone()),
            },
            Change::Queued {
                id: "b".into(),
                agent: None,
                prompt: "cancelled".into(),
                max_requests: Some(2),
                steering: false,
            },
            Change::Finished {
                id: "b".into(),
                status: Status::Cancelled,
                error: None,
                stats: None,
            },
            Change::Queued {
                id: "c".into(),
                agent: None,
                prompt: "interrupted".into(),
                max_requests: Some(1),
                steering: false,
            },
            Change::Started { id: "c".into() },
            Change::Finished {
                id: "c".into(),
                status: Status::Interrupted,
                error: Some("service restarted".into()),
                stats: None,
            },
        ] {
            let seq = db.load("s").await?.seq + 1;
            db.append("s", &Event { seq, change }).await?;
        }

        let check = |turns: &[Turn]| {
            assert_eq!(turns.len(), 3);
            assert_eq!(turns[0].max_requests, Some(4));
            assert_eq!(turns[0].stats, Some(stats.clone()));
            assert_eq!(turns[1].max_requests, Some(2));
            assert_eq!(turns[1].status, Status::Cancelled);
            assert!(turns[1].stats.is_none());
            assert_eq!(turns[2].max_requests, Some(1));
            assert_eq!(turns[2].status, Status::Interrupted);
            assert!(turns[2].stats.is_none());
        };
        check(&db.load("s").await?.turns);
        check(&db.history("s", None).await?);
        check(&db.branch_context("s").await?.turns);
        let model = db.model_context("s", "c", true).await?;
        assert_eq!(model.turns.len(), 1);
        assert_eq!(model.turns[0].max_requests, Some(4));
        assert_eq!(model.turns[0].stats, Some(stats.clone()));
        assert_eq!(db.turn("s", "a").await?.unwrap().max_requests, Some(4));
        assert_eq!(db.turn("s", "a").await?.unwrap().stats, Some(stats.clone()));
        let (tree_seq, _, _) = db.tree("s".into()).await?;
        assert_eq!(tree_seq, db.load("s").await?.seq);

        drop(db);
        let db = Store::open(path).await?;
        check(&db.load("s").await?.turns);
        let (tree_seq, _, _) = db.tree("s".into()).await?;
        db.navigate("s".into(), tree_seq, "a:t0".into()).await?;
        let partial = db.load("s").await?;
        assert_eq!(partial.turns.len(), 1);
        assert_eq!(partial.turns[0].status, Status::Completed);
        assert_eq!(partial.turns[0].max_requests, Some(4));
        assert!(
            partial.turns[0].stats.is_none(),
            "a partial branch slice must not leak future statistics"
        );
        let (tree_seq, _, _) = db.tree("s".into()).await?;
        db.navigate("s".into(), tree_seq, "c:a".into()).await?;
        check(&db.load("s").await?.turns);
        let model = db.model_context("s", "c", true).await?;
        assert_eq!(model.turns.len(), 1);
        assert_eq!(model.turns[0].max_requests, Some(4));
        assert_eq!(model.turns[0].stats, Some(stats));
        Ok(())
    }

    #[tokio::test]
    async fn old_database_gains_handoff_and_turn_stat_columns() -> Result<()> {
        use crate::metrics::Stats;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        {
            let legacy = Connection::open(&path)?;
            legacy.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, seq INTEGER NOT NULL DEFAULT 0,
                    activity INTEGER NOT NULL UNIQUE
                );
                CREATE TABLE agents (
                    session TEXT NOT NULL REFERENCES sessions(id), name TEXT NOT NULL,
                    agent_id TEXT NOT NULL UNIQUE, profile TEXT NOT NULL,
                    history TEXT NOT NULL DEFAULT '[]', PRIMARY KEY(session,name)
                );
                CREATE TABLE turns (
                    session TEXT NOT NULL REFERENCES sessions(id), id TEXT NOT NULL,
                    ordinal INTEGER NOT NULL, prompt TEXT NOT NULL, output TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL, error TEXT, choice TEXT,
                    tools TEXT NOT NULL DEFAULT '[]', guidance TEXT NOT NULL DEFAULT '[]',
                    context_tokens INTEGER, PRIMARY KEY(session,id), UNIQUE(session,ordinal)
                );
                INSERT INTO sessions VALUES ('s','old',1,1);
                INSERT INTO agents(session,name,agent_id,profile) VALUES ('s','a','id-a','default');
                INSERT INTO turns(session,id,ordinal,prompt,output,status)
                    VALUES ('s','legacy',1,'old prompt','old output','completed');",
            )?;
        }
        let db = Store::open(path).await?;
        db.run(|db| {
            for (table, column) in [
                ("turns", "max_requests"),
                ("turns", "stats"),
                ("agents", "handoff"),
            ] {
                let exists: bool = db.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1)"
                    ),
                    [column],
                    |row| row.get(0),
                )?;
                assert!(exists, "missing {table}.{column}");
            }
            let handoff: Option<String> = db.query_row(
                "SELECT handoff FROM agents WHERE agent_id='id-a'",
                [],
                |row| row.get(0),
            )?;
            assert!(handoff.is_none());
            Ok(())
        })
        .await?;
        let legacy = db.turn("s", "legacy").await?.unwrap();
        assert_eq!(legacy.max_requests, None);
        assert!(legacy.stats.is_none());
        let stats = Box::new(Stats::default());
        let seq = db.load("s").await?.seq;
        db.append(
            "s",
            &Event {
                seq: seq + 1,
                change: Change::Queued {
                    id: "new".into(),
                    agent: None,
                    prompt: "new".into(),
                    max_requests: Some(3),
                    steering: false,
                },
            },
        )
        .await?;
        db.append(
            "s",
            &Event {
                seq: seq + 2,
                change: Change::Started { id: "new".into() },
            },
        )
        .await?;
        db.append(
            "s",
            &Event {
                seq: seq + 3,
                change: Change::Finished {
                    id: "new".into(),
                    status: Status::Completed,
                    error: None,
                    stats: Some(stats.clone()),
                },
            },
        )
        .await?;
        let turn = db.turn("s", "new").await?.unwrap();
        assert_eq!(turn.max_requests, Some(3));
        assert_eq!(turn.stats, Some(stats));
        Ok(())
    }

    #[tokio::test]
    async fn legacy_session_models_do_not_block_session_delete() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        {
            let legacy = Connection::open(&path)?;
            legacy.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, seq INTEGER NOT NULL DEFAULT 0,
                    activity INTEGER NOT NULL UNIQUE
                );
                CREATE TABLE session_models (
                    session TEXT NOT NULL REFERENCES sessions(id), endpoint TEXT NOT NULL,
                    model TEXT NOT NULL, PRIMARY KEY(session,endpoint,model)
                );
                INSERT INTO sessions VALUES ('old','old',1,1);
                INSERT INTO session_models(session,endpoint,model)
                    VALUES ('old','https://example.org','old-model');",
            )?;
        }
        let db = Store::open(path).await?;
        db.delete("old".into(), 1).await?;
        db.run(|db| {
            let session: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id='old')",
                [],
                |row| row.get(0),
            )?;
            assert!(!session);
            let legacy: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_models')",
                [],
                |row| row.get(0),
            )?;
            assert!(!legacy);
            Ok(())
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn image_digest_survives_cleanup_and_clears_with_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("s.db");
        let db = Store::open(path.clone()).await?;
        db.create("s", "test", None, None, None).await?;
        let image = ImageData::from_bytes(&crate::raster::test_png())?;
        let (mime, bytes) = image.decode()?;
        let images = vec![(mime.clone(), bytes.clone())];
        let digest = image_digest(&images);
        assert_ne!(digest, image_digest(&[]));
        assert_ne!(
            digest,
            image_digest(&[(mime.clone(), bytes[..bytes.len() - 1].to_vec())])
        );
        assert_ne!(
            image_digest(&[(mime.clone(), bytes.clone()), (mime.clone(), bytes.clone())]),
            image_digest(&[])
        );
        db.append_images(
            "s",
            &Event {
                seq: 1,
                change: Change::Queued {
                    id: "a".into(),
                    agent: None,
                    prompt: "[Image #1] hi".into(),
                    max_requests: None,
                    steering: false,
                },
            },
            images.clone(),
        )
        .await?;
        assert_eq!(db.turn_image_digest("s", "a").await?, Some(digest));
        // Simulate a legacy queued row with raw images but no digest.
        db.run(|conn| {
            conn.execute(
                "DELETE FROM turn_image_digests WHERE session='s' AND turn='a'",
                [],
            )?;
            Ok(())
        })
        .await?;
        assert_eq!(db.turn_image_digest("s", "a").await?, None);
        db.append(
            "s",
            &Event {
                seq: 2,
                change: Change::Started { id: "a".into() },
            },
        )
        .await?;
        assert!(db.pending_images("s", "a").await?.is_empty());
        assert_eq!(db.turn_image_count("s", "a").await?, 0);
        assert_eq!(db.turn_image_digest("s", "a").await?, Some(digest));
        db.append(
            "s",
            &Event {
                seq: 3,
                change: Change::Finished {
                    id: "a".into(),
                    status: Status::Completed,
                    error: None,
                    stats: None,
                },
            },
        )
        .await?;
        assert_eq!(db.turn_image_digest("s", "a").await?, Some(digest));
        let seq = db.load("s").await?.seq;
        db.delete("s".into(), seq).await?;
        let left: i64 = db
            .run(|conn| {
                Ok(conn.query_row(
                    "SELECT count(*) FROM turn_image_digests WHERE session='s'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await?;
        assert_eq!(left, 0);
        Ok(())
    }

    #[tokio::test]
    async fn withdraw_clears_image_digest_but_keeps_expected_count() -> Result<()> {
        let db = Store::open(":memory:".into()).await?;
        db.create("s", "test", None, None, None).await?;
        let image = ImageData::from_bytes(&crate::raster::test_png())?;
        let (mime, bytes) = image.decode()?;
        db.append_images(
            "s",
            &Event {
                seq: 1,
                change: Change::Queued {
                    id: "w".into(),
                    agent: None,
                    prompt: "[Image #1] hi".into(),
                    max_requests: None,
                    steering: false,
                },
            },
            vec![(mime, bytes)],
        )
        .await?;
        assert!(db.turn_image_digest("s", "w").await?.is_some());
        db.append(
            "s",
            &Event {
                seq: 2,
                change: Change::Withdrawn {
                    id: "w".into(),
                    operation: "withdraw:w".into(),
                },
            },
        )
        .await?;
        assert_eq!(db.turn_image_digest("s", "w").await?, None);
        assert_eq!(db.turn_image_count("s", "w").await?, 1);
        assert!(db.pending_images("s", "w").await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn guided_clears_pending_images_count_and_digest() -> Result<()> {
        let db = Store::open(":memory:".into()).await?;
        db.create("s", "test", None, None, None).await?;
        let image = ImageData::from_bytes(&crate::raster::test_png())?;
        let (mime, bytes) = image.decode()?;
        db.append(
            "s",
            &Event {
                seq: 1,
                change: Change::Queued {
                    id: "run".into(),
                    agent: None,
                    prompt: "first".into(),
                    max_requests: None,
                    steering: false,
                },
            },
        )
        .await?;
        db.append(
            "s",
            &Event {
                seq: 2,
                change: Change::Started { id: "run".into() },
            },
        )
        .await?;
        db.append_images(
            "s",
            &Event {
                seq: 3,
                change: Change::Queued {
                    id: "steer-img".into(),
                    agent: None,
                    prompt: "[Image #1] look".into(),
                    max_requests: None,
                    steering: true,
                },
            },
            vec![(mime, bytes)],
        )
        .await?;
        assert_eq!(db.pending_images("s", "steer-img").await?.len(), 1);
        assert_eq!(db.turn_image_count("s", "steer-img").await?, 1);
        assert!(db.turn_image_digest("s", "steer-img").await?.is_some());

        db.append(
            "s",
            &Event {
                seq: 4,
                change: Change::Guided {
                    id: "run".into(),
                    input: crate::protocol::Guidance {
                        id: "steer-img".into(),
                        prompt: "[Image #1] look".into(),
                        at: crate::protocol::Anchor { offset: 0, seq: 3 },
                    },
                },
            },
        )
        .await?;
        assert!(db.pending_images("s", "steer-img").await?.is_empty());
        assert_eq!(db.turn_image_count("s", "steer-img").await?, 0);
        assert_eq!(db.turn_image_digest("s", "steer-img").await?, None);
        assert!(db.turn("s", "steer-img").await?.is_none());
        assert!(db.guided("s", "steer-img", "[Image #1] look").await?);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_wal_reads_succeed_while_writer_mutex_is_held() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("sessions.sqlite3")).await?;
        store.create("s", "concurrent", None, None, None).await?;
        store
            .append(
                "s",
                &Event {
                    seq: 1,
                    change: Change::Queued {
                        id: "t1".into(),
                        agent: None,
                        prompt: "hello".into(),
                        max_requests: None,
                        steering: false,
                    },
                },
            )
            .await?;
        store
            .append(
                "s",
                &Event {
                    seq: 2,
                    change: Change::Started { id: "t1".into() },
                },
            )
            .await?;
        store
            .append(
                "s",
                &Event {
                    seq: 3,
                    change: Change::Delta {
                        id: "t1".into(),
                        text: "world".into(),
                    },
                },
            )
            .await?;
        store
            .append(
                "s",
                &Event {
                    seq: 4,
                    change: Change::Finished {
                        id: "t1".into(),
                        status: Status::Completed,
                        error: None,
                        stats: None,
                    },
                },
            )
            .await?;

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let conn = store.conn.clone();
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock().unwrap();
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        locked_rx.recv().unwrap();

        let read_result = tokio::time::timeout(Duration::from_secs(3), async {
            let (snap, list, turn, exported) = tokio::try_join!(
                store.load("s"),
                store.list(false),
                store.turn("s", "t1"),
                store.export_session("s"),
            )?;
            assert_eq!(snap.title, "concurrent");
            assert_eq!(snap.seq, 4);
            assert_eq!(list.len(), 1);
            assert_eq!(turn.unwrap().output, "world");
            assert_eq!(exported["turns"][0]["output"], "world");
            Ok::<(), anyhow::Error>(())
        })
        .await;

        release_tx.send(()).unwrap();
        holder.join().unwrap();
        read_result??;
        Ok(())
    }

    #[tokio::test]
    async fn staged_draft_visible_to_readers_without_writing_to_disk() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("sessions.sqlite3")).await?;
        let draft_id = "unsaved-draft-zero-disk-xyz";
        let route = Route {
            provider: "lab".into(),
            selected_from: None,
            endpoint: "https://example.org".into(),
            model: "demo".into(),
        };
        let directory = PathBuf::from("/example/project");
        store
            .start(NewSession {
                session: draft_id.into(),
                title: "Staged".into(),
                route: Some(route.clone()),
                workspace: None,
                directory: Some(directory.clone()),
                choice: None,
            })
            .await?;
        let choice = Choice {
            provider: None,
            model: "demo".into(),
            effort: Some("high".into()),
        };
        store
            .append(
                draft_id,
                &Event {
                    seq: 1,
                    change: Change::Selected {
                        choice: choice.clone(),
                    },
                },
            )
            .await?;

        let snap = store.load(draft_id).await?;
        assert_eq!(snap.title, "Staged");
        assert_eq!(snap.seq, 1);
        assert_eq!(snap.choice, Some(choice));
        assert!(snap.turns.is_empty());
        assert_eq!(
            store.binding(draft_id).await?,
            (Some(route), None, Some(directory))
        );
        assert!(store.history(draft_id, None).await?.is_empty());
        assert!(store.replay(draft_id, 0).await?.is_none());
        let (tree_seq, nodes, active) = store.tree(draft_id.into()).await?;
        assert_eq!(tree_seq, 1);
        assert!(nodes.is_empty());
        assert!(active.is_none());
        assert!(store.list(true).await?.is_empty());
        assert!(store.export_session(draft_id).await.is_err());

        let needle = draft_id.as_bytes();
        for entry in std::fs::read_dir(dir.path())? {
            let path = entry?.path();
            if path.is_file() {
                let bytes = std::fs::read(&path)?;
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "draft session ID leaked into {}",
                    path.display()
                );
            }
        }

        assert!(store.discard_draft(draft_id.into()).await?);
        assert!(store.load(draft_id).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn legacy_web_drafts_imported_cleaned_up_and_user_version_set() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let legacy_path = dir.path().join("web-drafts.sqlite3");
        {
            let legacy = Connection::open(&legacy_path)?;
            legacy.execute_batch(
                "CREATE TABLE drafts(
                    session TEXT, device TEXT, name TEXT, body TEXT,
                    revision INTEGER, updated INTEGER, PRIMARY KEY(session,device)
                );
                INSERT INTO drafts VALUES('s','phone','Phone','draft body',3,unixepoch());
                INSERT INTO drafts VALUES('other','laptop','Laptop','keep me',1,unixepoch());",
            )?;
        }
        std::fs::write(dir.path().join("web-drafts.sqlite3-wal"), b"wal")?;
        std::fs::write(dir.path().join("web-drafts.sqlite3-shm"), b"shm")?;

        let store = Store::open(dir.path().join("sessions.sqlite3")).await?;
        let version: u32 = store
            .read(|db| Ok(db.query_row("PRAGMA user_version", [], |r| r.get(0))?))
            .await?;
        assert_eq!(version, SCHEMA_VERSION);
        assert!(!dir.path().join("web-drafts.sqlite3").exists());
        assert!(!dir.path().join("web-drafts.sqlite3-wal").exists());
        assert!(!dir.path().join("web-drafts.sqlite3-shm").exists());

        let loaded = crate::web::drafts::terminal(&store, "s".into(), None).await?;
        assert_eq!(loaded["drafts"][0]["device"], "phone");
        assert_eq!(loaded["drafts"][0]["text"], "draft body");
        assert_eq!(loaded["drafts"][0]["revision"], 3);

        store.create("s", "test", None, None, None).await?;
        store.delete("s".into(), 0).await?;
        let after_delete = crate::web::drafts::terminal(&store, "s".into(), None).await?;
        assert_eq!(after_delete["drafts"], serde_json::json!([]));
        let other = crate::web::drafts::terminal(&store, "other".into(), None).await?;
        assert_eq!(other["drafts"][0]["text"], "keep me");
        Ok(())
    }

    #[tokio::test]
    async fn schema_v2_migrates_legacy_agent_history_and_adds_turns_agent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sessions.sqlite3");
        {
            let legacy = Connection::open(&path)?;
            legacy.execute_batch(
                "PRAGMA user_version = 1;
                CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, seq INTEGER NOT NULL DEFAULT 0,
                    activity INTEGER NOT NULL UNIQUE
                );
                CREATE TABLE agents (
                    session TEXT NOT NULL REFERENCES sessions(id), name TEXT NOT NULL,
                    agent_id TEXT NOT NULL UNIQUE, profile TEXT NOT NULL,
                    history TEXT NOT NULL DEFAULT '[]', handoff TEXT, PRIMARY KEY(session,name)
                );
                CREATE TABLE turns (
                    session TEXT NOT NULL REFERENCES sessions(id), id TEXT NOT NULL,
                    ordinal INTEGER NOT NULL, prompt TEXT NOT NULL, output TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL, error TEXT, choice TEXT,
                    tools TEXT NOT NULL DEFAULT '[]', guidance TEXT NOT NULL DEFAULT '[]',
                    context_tokens INTEGER, max_requests INTEGER, stats TEXT,
                    PRIMARY KEY(session,id), UNIQUE(session,ordinal)
                );
                INSERT INTO sessions VALUES ('s', 'legacy', 1, 1);
                INSERT INTO agents(session, name, agent_id, profile, history)
                    VALUES ('s', 'worker', 'aid-1', 'default', '[[\"q0\",\"a0\"],[\"q1\",\"a1\"]]');
                INSERT INTO agents(session, name, agent_id, profile, history)
                    VALUES ('s', 'broken', 'aid-bad', 'default', 'not-valid-json');
                INSERT INTO turns(session, id, ordinal, prompt, output, status)
                    VALUES ('s', 't0', 1, 'hello', 'world', 'completed');",
            )?;
        }
        let store = Store::open(path).await?;
        let version: u32 = store
            .read(|db| Ok(db.query_row("PRAGMA user_version", [], |r| r.get(0))?))
            .await?;
        assert_eq!(version, SCHEMA_VERSION);

        // Legacy agents.history migrated into agent_turns and cleared.
        let cleared: String = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT history FROM agents WHERE agent_id='aid-1'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await?;
        assert_eq!(cleared, "[]");

        let turns = store.agent_history("s", "worker", None).await?;
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, "aid-1-0");
        assert_eq!(turns[0].prompt, "q0");
        assert_eq!(turns[0].output, "a0");
        assert_eq!(turns[1].id, "aid-1-1");
        assert_eq!(turns[1].prompt, "q1");
        assert_eq!(turns[1].output, "a1");

        // turns.agent column added and round-trips through persist + read_turn.
        assert_eq!(store.turn("s", "t0").await?.unwrap().agent, None);
        store
            .append(
                "s",
                &Event {
                    seq: 2,
                    change: Change::Queued {
                        id: "t1".into(),
                        agent: Some("worker".into()),
                        prompt: "direct task".into(),
                        max_requests: None,
                        steering: false,
                    },
                },
            )
            .await?;
        let saved = store.turn("s", "t1").await?.unwrap();
        assert_eq!(saved.agent.as_deref(), Some("worker"));
        assert_eq!(saved.prompt, "direct task");
        assert_eq!(
            store.load("s").await?.turns[1].agent.as_deref(),
            Some("worker")
        );
        Ok(())
    }
}
