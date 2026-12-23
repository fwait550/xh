//! Optional read-side history for browser viewers.
//!
//! This is deliberately separate from the session database: it is bounded,
//! expires, and can be removed without affecting conversations. Details that
//! are not tool calls/results (in particular raw reasoning) are never stored.
use crate::{
    detail::{Detail, Kind},
    protocol::ImageData,
};
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const ENABLE_ENV: &str = "XH_WEB_ARCHIVE";
const FILE_NAME: &str = "web-archive.sqlite3";

const PAGE_SIZE: i64 = 4096;
const MAX_PAGE_COUNT: i64 = 16384; // 64 MiB hard file cap.
const MAX_DETAIL_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Bounds {
    ttl_ms: i64,
    payload_bytes: i64,
    details_per_session: i64,
    images_per_session: i64,
}

const BOUNDS: Bounds = Bounds {
    ttl_ms: 7 * 24 * 60 * 60 * 1000,
    payload_bytes: 40 * 1024 * 1024,
    details_per_session: 512,
    images_per_session: 64,
};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS archive_details (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session TEXT NOT NULL,
    turn TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('call','result')),
    step INTEGER NOT NULL,
    payload TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS archive_details_session
    ON archive_details(session, created_ms, id);
CREATE INDEX IF NOT EXISTS archive_details_created
    ON archive_details(created_ms);
CREATE TABLE IF NOT EXISTS archive_images (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session TEXT NOT NULL,
    turn TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    mime TEXT NOT NULL,
    bytes BLOB NOT NULL,
    size INTEGER NOT NULL,
    created_ms INTEGER NOT NULL,
    UNIQUE(session, turn, ordinal)
);
CREATE INDEX IF NOT EXISTS archive_images_session
    ON archive_images(session, created_ms, id);
CREATE INDEX IF NOT EXISTS archive_images_created
    ON archive_images(created_ms);
";

fn opt_in(value: Option<&OsStr>) -> bool {
    value == Some(OsStr::new("1"))
}

fn enabled() -> bool {
    opt_in(std::env::var_os(ENABLE_ENV).as_deref())
}

pub(crate) fn is_enabled() -> bool {
    enabled()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn archive_path(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

fn disabled_summary() -> Value {
    json!({"enabled": false, "details": [], "images": []})
}

fn empty_summary() -> Value {
    json!({"enabled": true, "details": [], "images": []})
}

#[cfg(unix)]
pub(super) fn private_file(path: &Path) -> Result<()> {
    use std::io::ErrorKind;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            bail!("web archive path is not a regular file")
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error).context("cannot create private web archive file");
                }
            }
        }
        Err(error) => return Err(error).context("cannot inspect web archive file"),
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .context("cannot restrict web archive permissions")
}

#[cfg(not(unix))]
pub(super) fn private_file(path: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path)
        && !metadata.is_file()
    {
        bail!("web archive path is not a regular file");
    }
    Ok(())
}

fn open_conn(dir: &Path) -> Result<Connection> {
    if !dir.is_dir() {
        bail!("profile directory unavailable for web archive");
    }
    let path = archive_path(dir);
    private_file(&path)?;
    let conn = Connection::open(&path).context("cannot open web archive")?;
    conn.busy_timeout(Duration::from_millis(750))?;
    conn.execute_batch(&format!(
        "PRAGMA page_size={PAGE_SIZE}; PRAGMA max_page_count={MAX_PAGE_COUNT};"
    ))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA temp_store=MEMORY;
         PRAGMA wal_autocheckpoint=64;
         PRAGMA journal_size_limit=1048576;",
    )?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

fn prune_with(tx: &Transaction<'_>, session: &str, now: i64, bounds: Bounds) -> Result<()> {
    let cutoff = now.saturating_sub(bounds.ttl_ms);
    tx.execute(
        "DELETE FROM archive_details WHERE created_ms < ?1",
        [cutoff],
    )?;
    tx.execute("DELETE FROM archive_images WHERE created_ms < ?1", [cutoff])?;

    for (table, cap) in [
        ("archive_details", bounds.details_per_session),
        ("archive_images", bounds.images_per_session),
    ] {
        let count: i64 = tx.query_row(
            &format!("SELECT count(*) FROM {table} WHERE session=?1"),
            [session],
            |row| row.get(0),
        )?;
        if count > cap {
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE id IN (
                        SELECT id FROM {table} WHERE session=?1
                        ORDER BY created_ms ASC, id ASC LIMIT ?2
                    )"
                ),
                params![session, count - cap],
            )?;
        }
    }

    let detail_total: i64 = tx.query_row(
        "SELECT COALESCE(SUM(bytes),0) FROM archive_details",
        [],
        |row| row.get(0),
    )?;
    let image_total: i64 = tx.query_row(
        "SELECT COALESCE(SUM(size),0) FROM archive_images",
        [],
        |row| row.get(0),
    )?;
    let mut total = detail_total + image_total;
    while total > bounds.payload_bytes {
        let detail: Option<(i64, i64, i64)> = tx
            .query_row(
                "SELECT id,created_ms,bytes FROM archive_details
                 ORDER BY created_ms ASC, id ASC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let image: Option<(i64, i64, i64)> = tx
            .query_row(
                "SELECT id,created_ms,size FROM archive_images
                 ORDER BY created_ms ASC, id ASC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let removed = match (detail, image) {
            (None, None) => break,
            (Some((id, _, size)), None) => {
                tx.execute("DELETE FROM archive_details WHERE id=?1", [id])?;
                size
            }
            (None, Some((id, _, size))) => {
                tx.execute("DELETE FROM archive_images WHERE id=?1", [id])?;
                size
            }
            (Some(detail), Some(image)) => {
                if (detail.1, detail.0) <= (image.1, image.0) {
                    tx.execute("DELETE FROM archive_details WHERE id=?1", [detail.0])?;
                    detail.2
                } else {
                    tx.execute("DELETE FROM archive_images WHERE id=?1", [image.0])?;
                    image.2
                }
            }
        };
        total = total.saturating_sub(removed);
    }
    Ok(())
}

fn record_detail_bounded(
    dir: &Path,
    session: &str,
    detail: &Detail,
    now: i64,
    bounds: Bounds,
) -> Result<bool> {
    let (kind, step) = match &detail.kind {
        Kind::Call(step) => ("call", i64::try_from(*step).unwrap_or(i64::MAX)),
        Kind::Result(step) => ("result", i64::try_from(*step).unwrap_or(i64::MAX)),
        // Raw reasoning never enters the archive.
        Kind::Thinking => return Ok(false),
    };
    let payload = serde_json::to_string(detail).context("cannot encode tool detail")?;
    let bytes = i64::try_from(payload.len()).unwrap_or(i64::MAX);
    if payload.len() > MAX_DETAIL_BYTES {
        return Ok(false);
    }
    let mut conn = open_conn(dir)?;
    let tx = conn.transaction()?;
    // Free expired/over-budget pages before inserting so a full file can reuse them.
    prune_with(&tx, session, now, bounds)?;
    tx.execute(
        "INSERT INTO archive_details(session,turn,kind,step,payload,bytes,created_ms)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![session, detail.turn, kind, step, payload, bytes, now],
    )?;
    prune_with(&tx, session, now, bounds)?;
    tx.commit()?;
    Ok(true)
}

fn record_detail_at(dir: &Path, session: &str, detail: &Detail, now: i64) -> Result<bool> {
    record_detail_bounded(dir, session, detail, now, BOUNDS)
}

fn record_images_bounded(
    dir: &Path,
    session: &str,
    turn: &str,
    images: &[(String, Vec<u8>)],
    now: i64,
    bounds: Bounds,
) -> Result<()> {
    let mut conn = open_conn(dir)?;
    let tx = conn.transaction()?;
    prune_with(&tx, session, now, bounds)?;
    for (ordinal, (mime, bytes)) in images.iter().enumerate() {
        let Ok(ordinal) = i64::try_from(ordinal) else {
            continue;
        };
        let valid_mime = !mime.is_empty()
            && mime.len() <= 128
            && mime.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'+' | b'-')
            });
        if !valid_mime || bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
            continue;
        }
        tx.execute(
            "INSERT OR IGNORE INTO archive_images
                (session,turn,ordinal,mime,bytes,size,created_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![session, turn, ordinal, mime, bytes, bytes.len() as i64, now],
        )?;
    }
    prune_with(&tx, session, now, bounds)?;
    tx.commit()?;
    Ok(())
}

fn record_images_at(
    dir: &Path,
    session: &str,
    turn: &str,
    images: &[(String, Vec<u8>)],
    now: i64,
) -> Result<()> {
    record_images_bounded(dir, session, turn, images, now, BOUNDS)
}

fn get_at(dir: &Path, session: &str, now: i64) -> Result<Value> {
    let path = archive_path(dir);
    if !path.is_file() {
        return Ok(empty_summary());
    }
    let conn = open_conn(dir)?;
    let cutoff = now.saturating_sub(BOUNDS.ttl_ms);

    let mut details = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT id,turn,kind,step,bytes,created_ms FROM archive_details
         WHERE session=?1 AND created_ms>=?2 ORDER BY created_ms ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![session, cutoff], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    for row in rows {
        let (id, turn, kind, step, bytes, created_ms) = row?;
        details.push(json!({
            "id": format!("d{id}"),
            "turn": turn,
            "kind": kind,
            "step": step,
            "bytes": bytes,
            "created_ms": created_ms,
        }));
    }

    let mut images = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT id,turn,ordinal,mime,size,created_ms FROM archive_images
         WHERE session=?1 AND created_ms>=?2 ORDER BY created_ms ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![session, cutoff], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    for row in rows {
        let (id, turn, ordinal, mime, size, created_ms) = row?;
        images.push(json!({
            "id": format!("i{id}"),
            "turn": turn,
            "index": ordinal,
            "mime": mime,
            "bytes": size,
            "created_ms": created_ms,
        }));
    }

    Ok(json!({"enabled": true, "details": details, "images": images}))
}

enum ItemId {
    Detail(i64),
    Image(i64),
}

fn parse_item_id(id: &str) -> Option<ItemId> {
    let bytes = id.as_bytes();
    let (kind, digits) = bytes.split_first()?;
    if digits.is_empty()
        || digits.len() > 18
        || digits[0] == b'0'
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let number = std::str::from_utf8(digits).ok()?.parse::<i64>().ok()?;
    match kind {
        b'd' => Some(ItemId::Detail(number)),
        b'i' => Some(ItemId::Image(number)),
        _ => None,
    }
}

fn item_at(dir: &Path, session: &str, id: &str, now: i64) -> Result<Value> {
    let item = parse_item_id(id).ok_or_else(|| anyhow!("invalid archive item id"))?;
    let path = archive_path(dir);
    if !path.is_file() {
        bail!("archive item not found");
    }
    let conn = open_conn(dir)?;
    let cutoff = now.saturating_sub(BOUNDS.ttl_ms);
    match item {
        ItemId::Detail(number) => {
            let payload: Option<String> = conn
                .query_row(
                    "SELECT payload FROM archive_details
                     WHERE session=?1 AND id=?2 AND created_ms>=?3",
                    params![session, number, cutoff],
                    |row| row.get(0),
                )
                .optional()?;
            let payload = payload.ok_or_else(|| anyhow!("archive item not found"))?;
            serde_json::from_str(&payload).context("invalid archived detail")
        }
        ItemId::Image(number) => {
            let row: Option<(String, Vec<u8>)> = conn
                .query_row(
                    "SELECT mime,bytes FROM archive_images
                     WHERE session=?1 AND id=?2 AND created_ms>=?3",
                    params![session, number, cutoff],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let (mime, bytes) = row.ok_or_else(|| anyhow!("archive item not found"))?;
            serde_json::to_value(ImageData::from_parts(mime, &bytes))
                .context("cannot encode archived image")
        }
    }
}

fn delete_session_at(dir: &Path, session: &str) -> Result<()> {
    if !archive_path(dir).is_file() {
        return Ok(());
    }
    let mut conn = open_conn(dir)?;
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM archive_details WHERE session=?1", [session])?;
    tx.execute("DELETE FROM archive_images WHERE session=?1", [session])?;
    tx.commit()?;
    Ok(())
}

/// Summary index of archived tool details and submitted images for a session.
/// Disabled archives never create or open the archive file.
pub(crate) async fn get(dir: &Path, session: &str) -> Result<Value> {
    if !enabled() {
        return Ok(disabled_summary());
    }
    let (dir, session, now) = (dir.to_path_buf(), session.to_owned(), now_ms());
    tokio::task::spawn_blocking(move || get_at(&dir, &session, now)).await?
}

/// One archived tool detail or submitted image, selected by an opaque summary ID.
pub(crate) async fn item(dir: &Path, session: &str, id: &str) -> Result<Value> {
    parse_item_id(id).ok_or_else(|| anyhow!("invalid archive item id"))?;
    if !enabled() {
        bail!("web archive is disabled");
    }
    let (dir, session, id, now) = (
        dir.to_path_buf(),
        session.to_owned(),
        id.to_owned(),
        now_ms(),
    );
    tokio::task::spawn_blocking(move || item_at(&dir, &session, &id, now)).await?
}

fn log_error(error: impl std::fmt::Display) {
    eprintln!("xh: web archive: {error}");
}

pub(crate) async fn record_detail(dir: &Path, session: &str, detail: &Detail) {
    if !enabled() || matches!(detail.kind, Kind::Thinking) {
        return;
    }
    let (dir, session, detail) = (dir.to_path_buf(), session.to_owned(), detail.clone());
    let result =
        tokio::task::spawn_blocking(move || record_detail_at(&dir, &session, &detail, now_ms()))
            .await;
    match result {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => log_error(format!("{error:#}")),
        Err(error) => log_error(format!("archive task failed: {error}")),
    }
}

pub(crate) async fn record_images(
    dir: &Path,
    session: &str,
    turn: &str,
    images: &[(String, Vec<u8>)],
) {
    if !enabled() || images.is_empty() {
        return;
    }
    let (dir, session, turn, images) = (
        dir.to_path_buf(),
        session.to_owned(),
        turn.to_owned(),
        images.to_vec(),
    );
    let result = tokio::task::spawn_blocking(move || {
        record_images_at(&dir, &session, &turn, &images, now_ms())
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => log_error(format!("{error:#}")),
        Err(error) => log_error(format!("archive task failed: {error}")),
    }
}

pub(crate) async fn delete_session(dir: &Path, session: &str) {
    if !archive_path(dir).is_file() {
        return;
    }
    let (dir, session) = (dir.to_path_buf(), session.to_owned());
    let result = tokio::task::spawn_blocking(move || delete_session_at(&dir, &session)).await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => log_error(format!("{error:#}")),
        Err(error) => log_error(format!("delete task failed: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{detail::Preview, protocol::Anchor, raster::test_png};

    fn detail(turn: &str, kind: Kind, text: &str) -> Detail {
        Detail {
            at: Anchor { offset: 0, seq: 1 },
            turn: turn.into(),
            kind,
            preview: Some(Preview::Skill {
                description: "skill preview".into(),
            }),
            text: text.into(),
            started_ms: Some(10),
            elapsed_ms: None,
        }
    }

    fn bounded(ttl_ms: i64, payload_bytes: i64) -> Bounds {
        Bounds {
            ttl_ms,
            payload_bytes,
            details_per_session: 2,
            images_per_session: 1,
        }
    }

    #[test]
    fn opt_in_requires_exact_one() {
        assert!(opt_in(Some(OsStr::new("1"))));
        assert!(!opt_in(None));
        assert!(!opt_in(Some(OsStr::new("0"))));
        assert!(!opt_in(Some(OsStr::new("true"))));
        assert!(!opt_in(Some(OsStr::new("01"))));
        assert!(!opt_in(Some(OsStr::new(" 1"))));
    }

    #[test]
    fn serves_only_tool_details_and_submitted_images() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let now = 1_000_000;
        let thinking = detail("t1", Kind::Thinking, "secret reasoning");
        let call = detail("t1", Kind::Call(0), "tool call text");
        let result = detail("t1", Kind::Result(0), "tool result text");

        assert!(!record_detail_at(dir, "s", &thinking, now)?);
        assert!(!archive_path(dir).exists());
        assert!(record_detail_at(dir, "s", &call, now + 1)?);
        assert!(record_detail_at(dir, "s", &result, now + 2)?);
        let png = test_png();
        record_images_at(
            dir,
            "s",
            "t2",
            &[("image/png".into(), png.to_vec())],
            now + 3,
        )?;

        let summary = get_at(dir, "s", now + 4)?;
        assert_eq!(summary["enabled"], true);
        let details = summary["details"].as_array().context("details array")?;
        assert_eq!(details.len(), 2);
        assert_eq!(details[0]["id"], "d1");
        assert_eq!(details[0]["turn"], "t1");
        assert_eq!(details[0]["kind"], "call");
        assert_eq!(details[0]["step"], 0);
        assert_eq!(details[1]["id"], "d2");
        assert_eq!(details[1]["kind"], "result");
        let images = summary["images"].as_array().context("images array")?;
        assert_eq!(images.len(), 1);
        assert_eq!(images[0]["id"], "i1");
        assert_eq!(images[0]["turn"], "t2");
        assert_eq!(images[0]["index"], 0);
        assert_eq!(images[0]["mime"], "image/png");
        assert_eq!(images[0]["bytes"], png.len() as u64);
        let index = summary.to_string();
        assert!(!index.contains("secret reasoning"));
        assert!(!index.contains("tool call text"));

        assert_eq!(
            item_at(dir, "s", "d1", now + 4)?,
            serde_json::to_value(&call)?
        );
        assert_eq!(
            item_at(dir, "s", "d2", now + 4)?,
            serde_json::to_value(&result)?
        );
        let expected = serde_json::to_value(ImageData::from_parts("image/png".into(), &png))?;
        assert_eq!(item_at(dir, "s", "i1", now + 4)?, expected);

        // IDs are opaque, canonical, and scoped to a session; they never name paths.
        assert!(
            get_at(dir, "other", now + 4)?["details"]
                .as_array()
                .is_some_and(Vec::is_empty)
        );
        assert!(item_at(dir, "other", "d1", now + 4).is_err());
        for bad in [
            "",
            "d",
            "i",
            "d0",
            "i0",
            "d01",
            "d+1",
            "d-1",
            "d1 ",
            "D1",
            "../d1",
            "d1/../../i1",
            "d9999999999999999999",
            "i999",
        ] {
            assert!(item_at(dir, "s", bad, now + 4).is_err(), "accepted {bad:?}");
        }

        // The archive is a separate profile file and private on Unix.
        assert!(archive_path(dir).is_file());
        assert!(!dir.join("sessions.sqlite3").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(archive_path(dir))?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let conn = open_conn(dir)?;
        let max_pages: i64 = conn.query_row("PRAGMA max_page_count", [], |row| row.get(0))?;
        assert_eq!(max_pages, MAX_PAGE_COUNT);
        Ok(())
    }

    #[test]
    fn skips_oversized_and_invalid_entries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let huge = detail("t", Kind::Call(0), &"x".repeat(MAX_DETAIL_BYTES));
        assert!(!record_detail_at(dir, "s", &huge, 1)?);
        assert!(!archive_path(dir).exists());

        record_images_at(
            dir,
            "s",
            "t",
            &[
                (String::new(), b"bytes".to_vec()),
                ("image/png".into(), Vec::new()),
                ("bad mime\r\n".into(), b"bytes".to_vec()),
            ],
            1,
        )?;
        let summary = get_at(dir, "s", 2)?;
        assert!(summary["images"].as_array().is_some_and(Vec::is_empty));
        Ok(())
    }

    #[test]
    fn expires_caps_and_prunes_to_payload_budget() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let now = 200_000;
        let first = detail("t", Kind::Call(0), "first");
        let second = detail("t", Kind::Call(1), "second");
        let third = detail("t", Kind::Result(0), "third");
        let fourth = detail("t", Kind::Result(1), "fourth");
        let bounds = bounded(0, i64::MAX);
        record_detail_bounded(dir, "s", &first, now, bounds)?;
        record_detail_bounded(dir, "s", &second, now + 1, bounds)?;
        // TTL zero prunes rows strictly older than the new write.
        let summary = get_at(dir, "s", now + 1)?;
        assert_eq!(summary["details"].as_array().map(Vec::len), Some(1));
        assert_eq!(summary["details"][0]["id"], "d2");

        // Per-session row caps keep the newest rows.
        let cap = bounded(10_000, i64::MAX);
        record_detail_bounded(dir, "s", &third, now + 2, cap)?;
        record_detail_bounded(dir, "s", &fourth, now + 3, cap)?;
        let summary = get_at(dir, "s", now + 4)?;
        let details = summary["details"].as_array().context("details")?;
        assert_eq!(details.len(), 2);
        assert_eq!(details[0]["id"], "d3");
        assert_eq!(details[1]["id"], "d4");

        // Default TTL hides expired rows from index and item reads.
        let summary = get_at(dir, "s", now + BOUNDS.ttl_ms + 4)?;
        assert!(summary["details"].as_array().is_some_and(Vec::is_empty));
        assert!(item_at(dir, "s", "d3", now + BOUNDS.ttl_ms + 4).is_err());

        let sdir = tempfile::tempdir()?;
        let payload = serde_json::to_string(&first)?.len() as i64;
        let budget = bounded(100_000, payload + 8);
        record_detail_bounded(sdir.path(), "s", &first, 1, budget)?;
        record_images_bounded(
            sdir.path(),
            "s",
            "t",
            &[("image/png".into(), b"tiny-image".to_vec())],
            2,
            budget,
        )?;
        record_detail_bounded(sdir.path(), "s", &second, 3, budget)?;
        let summary = get_at(sdir.path(), "s", 4)?;
        assert_eq!(summary["details"].as_array().map(Vec::len), Some(1));
        assert_eq!(summary["details"][0]["id"], "d2");
        assert!(summary["images"].as_array().is_some_and(Vec::is_empty));
        Ok(())
    }

    #[test]
    fn delete_session_removes_only_that_session() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let now = 50_000;
        record_detail_at(dir, "a", &detail("t", Kind::Call(0), "a"), now)?;
        record_detail_at(dir, "b", &detail("t", Kind::Call(0), "b"), now)?;
        record_images_at(
            dir,
            "a",
            "t",
            &[("image/png".into(), test_png().to_vec())],
            now,
        )?;
        delete_session_at(dir, "a")?;
        let a = get_at(dir, "a", now + 1)?;
        assert!(a["details"].as_array().is_some_and(Vec::is_empty));
        assert!(a["images"].as_array().is_some_and(Vec::is_empty));
        let b = get_at(dir, "b", now + 1)?;
        assert_eq!(b["details"].as_array().map(Vec::len), Some(1));
        Ok(())
    }
}
