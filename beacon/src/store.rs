use std::fs;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

pub const ROOT_PARENT: &str = "0";
pub const MAX_SYNC_RECORDS: i64 = 50_000;
const READER_POOL_SIZE: usize = 2;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS items (
    path        TEXT PRIMARY KEY,
    parent      TEXT NOT NULL,
    name        TEXT NOT NULL,
    root_name   TEXT NOT NULL,
    is_dir      INTEGER NOT NULL,
    class       TEXT NOT NULL DEFAULT '',
    mime        TEXT NOT NULL DEFAULT '',
    size        INTEGER NOT NULL DEFAULT 0,
    mtime       INTEGER NOT NULL DEFAULT 0,
    duration    TEXT NOT NULL DEFAULT '',
    resolution  TEXT NOT NULL DEFAULT '',
    sub_path    TEXT NOT NULL DEFAULT '',
    art_path    TEXT NOT NULL DEFAULT '',
    has_cover   INTEGER NOT NULL DEFAULT 0,
    date_added  INTEGER NOT NULL DEFAULT 0,
    probed      INTEGER NOT NULL DEFAULT 0,
    seen_gen    INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_items_root ON items(root_name);
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sync_records (
    kind  TEXT NOT NULL,
    key   TEXT NOT NULL,
    value TEXT NOT NULL,
    rev   INTEGER NOT NULL,
    PRIMARY KEY (kind, key)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_sync_records_rev ON sync_records(rev);
";

const ADDITIVE_MIGRATIONS: &[&str] = &[
    "ALTER TABLE items ADD COLUMN sub_path TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE items ADD COLUMN probed INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE items ADD COLUMN art_path TEXT NOT NULL DEFAULT ''",
    "ALTER TABLE items ADD COLUMN has_cover INTEGER NOT NULL DEFAULT 0",
];

const POST_MIGRATIONS: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS idx_items_probed ON items(probed, is_dir)",
    "CREATE INDEX IF NOT EXISTS idx_items_browse ON items(parent, is_dir DESC, name COLLATE NOCASE)",
    "DROP INDEX IF EXISTS idx_items_parent",
];

const COLUMNS: &str = "path, parent, name, root_name, is_dir, class, mime, size, mtime, duration, resolution, sub_path, art_path, has_cover, date_added, probed, seen_gen";
const PREFIXED_COLUMNS: &str = "i.path, i.parent, i.name, i.root_name, i.is_dir, i.class, i.mime, i.size, i.mtime, i.duration, i.resolution, i.sub_path, i.art_path, i.has_cover, i.date_added, i.probed, i.seen_gen";

const PUT_SQL: &str = "
INSERT INTO items (path, parent, name, root_name, is_dir, class, mime, size, mtime, duration, resolution, sub_path, art_path, has_cover, date_added, probed, seen_gen)
VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)
ON CONFLICT(path) DO UPDATE SET
    parent=excluded.parent, name=excluded.name, root_name=excluded.root_name,
    is_dir=excluded.is_dir, class=excluded.class, mime=excluded.mime,
    size=excluded.size, mtime=excluded.mtime,
    sub_path=CASE WHEN excluded.sub_path<>'' THEN excluded.sub_path ELSE items.sub_path END,
    art_path=CASE WHEN excluded.art_path<>'' THEN excluded.art_path ELSE items.art_path END,
    probed=CASE WHEN items.size<>excluded.size OR items.mtime<>excluded.mtime THEN 0 ELSE items.probed END,
    seen_gen=excluded.seen_gen";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum ProbeState {
    #[default]
    Pending = 0,
    Done = 1,
    Failed = 2,
}

impl ProbeState {
    fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Done,
            2 => Self::Failed,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Item {
    pub path: String,
    pub parent: String,
    pub name: String,
    pub root_name: String,
    pub is_dir: bool,
    pub class: String,
    pub mime: String,
    pub size: i64,
    pub mtime: i64,
    pub duration: String,
    pub resolution: String,
    pub sub_path: String,
    pub art_path: String,
    pub has_cover: bool,
    pub date_added: i64,
    pub probed: ProbeState,
    pub seen_gen: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub duration: String,
    pub resolution: String,
    pub sub_path: String,
    pub art_path: String,
    pub has_cover: bool,
    pub state: ProbeState,
}

#[derive(Debug, Clone)]
pub struct ChildRow {
    pub item: Item,
    pub child_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRecord {
    pub kind: String,
    pub key: String,
    pub value: Box<RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    pub epoch: String,
    pub rev: i64,
}

#[derive(Debug)]
pub enum StoreError {
    NotFound,
    SyncConflict,
    SyncFull,
    Sql(rusqlite::Error),
    Io(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("store: not found"),
            Self::SyncConflict => f.write_str("store: sync state changed, pull again"),
            Self::SyncFull => f.write_str("store: too many sync records"),
            Self::Sql(e) => write!(f, "store: {e}"),
            Self::Io(e) => write!(f, "store: {e}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}

pub struct Store {
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
}

struct ReaderGuard<'a> {
    pool: &'a Mutex<Vec<Connection>>,
    conn: Option<Connection>,
}

impl Deref for ReaderGuard<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().unwrap()
    }
}

impl DerefMut for ReaderGuard<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().unwrap()
    }
}

impl Drop for ReaderGuard<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.conn.take() {
            self.pool.lock().unwrap_or_else(|e| e.into_inner()).push(c);
        }
    }
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir).map_err(|e| StoreError::Io(e.to_string()))?;
        }

        let writer = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        apply_pragmas(&writer, true)?;

        writer.execute_batch(SCHEMA)?;
        for stmt in ADDITIVE_MIGRATIONS {
            match writer.execute(stmt, []) {
                Ok(_) => {}
                Err(e) if is_duplicate_column(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }
        for stmt in POST_MIGRATIONS {
            writer.execute(stmt, [])?;
        }
        repair_probe_states(&writer)?;

        let mut readers = Vec::with_capacity(READER_POOL_SIZE);
        for _ in 0..READER_POOL_SIZE {
            let r = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            apply_pragmas(&r, false)?;
            readers.push(r);
        }

        Ok(Self {
            writer: Mutex::new(writer),
            readers: Mutex::new(readers),
        })
    }

    fn reader(&self) -> Result<ReaderGuard<'_>, StoreError> {
        let conn = self.readers.lock().unwrap_or_else(|e| e.into_inner()).pop();
        if let Some(c) = conn {
            return Ok(ReaderGuard {
                pool: &self.readers,
                conn: Some(c),
            });
        }
        // Fallback if both readers are temporarily checked out: wait on writer lock.
        Err(StoreError::Io("reader pool momentarily busy".into()))
    }

    fn with_reader<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        match self.reader() {
            Ok(guard) => f(&guard),
            Err(_) => {
                let w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
                f(&w)
            }
        }
    }

    pub fn put(&self, it: &Item) -> Result<(), StoreError> {
        let w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        w.execute(
            PUT_SQL,
            params![
                it.path,
                it.parent,
                it.name,
                it.root_name,
                it.is_dir as i32,
                it.class,
                it.mime,
                it.size,
                it.mtime,
                it.duration,
                it.resolution,
                it.sub_path,
                it.art_path,
                it.has_cover as i32,
                it.date_added,
                it.probed as i32,
                it.seen_gen
            ],
        )?;
        Ok(())
    }

    pub fn put_batch(&self, items: &[Item]) -> Result<(), StoreError> {
        if items.is_empty() {
            return Ok(());
        }
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = w.transaction()?;
        {
            let mut stmt = tx.prepare_cached(PUT_SQL)?;
            for it in items {
                stmt.execute(params![
                    it.path,
                    it.parent,
                    it.name,
                    it.root_name,
                    it.is_dir as i32,
                    it.class,
                    it.mime,
                    it.size,
                    it.mtime,
                    it.duration,
                    it.resolution,
                    it.sub_path,
                    it.art_path,
                    it.has_cover as i32,
                    it.date_added,
                    it.probed as i32,
                    it.seen_gen
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Touches `seen_gen` on an existing row without altering size/mtime/probed.
    /// Returns true if a row existed and was updated.
    pub fn touch_seen_gen(&self, path: &str, seen_gen: i64) -> Result<bool, StoreError> {
        let w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let changed = w.execute(
            "UPDATE items SET seen_gen=?1 WHERE path=?2",
            params![seen_gen, path],
        )?;
        Ok(changed > 0)
    }

    pub fn update_metadata(&self, path: &str, m: &Metadata) -> Result<(), StoreError> {
        let w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        w.execute(
            "UPDATE items SET duration=?1, resolution=?2, sub_path=?3, art_path=?4, has_cover=?5, probed=?6 WHERE path=?7",
            params![
                m.duration,
                m.resolution,
                m.sub_path,
                m.art_path,
                m.has_cover as i32,
                m.state as i32,
                path
            ],
        )?;
        Ok(())
    }

    pub fn update_sidecars(
        &self,
        path: &str,
        sub_path: &str,
        art_path: &str,
    ) -> Result<(), StoreError> {
        let w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        w.execute(
            "UPDATE items SET sub_path=?1, art_path=?2 WHERE path=?3",
            params![sub_path, art_path, path],
        )?;
        Ok(())
    }

    pub fn dir_media_items(&self, parent: &str) -> Result<Vec<Item>, StoreError> {
        self.with_reader(|c| {
            let sql = format!("SELECT {COLUMNS} FROM items WHERE parent=?1 AND is_dir=0");
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params![parent], scan_item)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    pub fn reset_failed_probes(&self) -> Result<usize, StoreError> {
        let w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let n = w.execute(
            "UPDATE items SET probed=?1 WHERE probed=?2",
            params![ProbeState::Pending as i32, ProbeState::Failed as i32],
        )?;
        Ok(n)
    }

    pub fn items_needing_metadata(&self, limit: i64) -> Result<Vec<Item>, StoreError> {
        self.with_reader(|c| {
            let sql = format!("SELECT {COLUMNS} FROM items WHERE is_dir=0 AND probed=?1 LIMIT ?2");
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params![ProbeState::Pending as i32, limit], scan_item)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    pub fn get(&self, path: &str) -> Result<Item, StoreError> {
        self.with_reader(|c| {
            let sql = format!("SELECT {COLUMNS} FROM items WHERE path=?1");
            c.query_row(&sql, params![path], scan_item)
                .optional()?
                .ok_or(StoreError::NotFound)
        })
    }

    pub fn children(
        &self,
        parent: &str,
        offset: i64,
        limit: i64,
        desc: bool,
    ) -> Result<Vec<ChildRow>, StoreError> {
        self.with_reader(|c| {
            let dir = if desc { "DESC" } else { "ASC" };
            let mut sql = format!(
                "SELECT {PREFIXED_COLUMNS}, \
                 (SELECT COUNT(*) FROM items c WHERE c.parent = i.path) AS child_count \
                 FROM items i WHERE i.parent = ?1 \
                 ORDER BY i.is_dir DESC, i.name COLLATE NOCASE {dir}"
            );
            let cap_hint = limit.clamp(0, 256) as usize;
            let mut out = Vec::with_capacity(cap_hint);
            if limit > 0 {
                sql.push_str(" LIMIT ?2 OFFSET ?3");
                let mut stmt = c.prepare(&sql)?;
                let rows = stmt.query_map(params![parent, limit, offset.max(0)], scan_child_row)?;
                for r in rows {
                    out.push(r?);
                }
            } else if offset > 0 {
                sql.push_str(" LIMIT -1 OFFSET ?2");
                let mut stmt = c.prepare(&sql)?;
                let rows = stmt.query_map(params![parent, offset], scan_child_row)?;
                for r in rows {
                    out.push(r?);
                }
            } else {
                let mut stmt = c.prepare(&sql)?;
                let rows = stmt.query_map(params![parent], scan_child_row)?;
                for r in rows {
                    out.push(r?);
                }
            }
            Ok(out)
        })
    }

    pub fn search(
        &self,
        title_substr: Option<&str>,
        class_prefix: Option<&str>,
        offset: i64,
        limit: i64,
        desc: bool,
    ) -> Result<(Vec<ChildRow>, i64), StoreError> {
        self.with_reader(|c| {
            let dir = if desc { "DESC" } else { "ASC" };
            let mut conds = vec!["i.is_dir = 0".to_string()];
            let mut bound: Vec<String> = Vec::new();
            if let Some(t) = title_substr
                && !t.is_empty()
            {
                let escaped = escape_like(&t.to_lowercase());
                bound.push(format!("%{escaped}%"));
                conds.push(format!("LOWER(i.name) LIKE ?{} ESCAPE '\\'", bound.len()));
            }
            if let Some(cls) = class_prefix
                && !cls.is_empty()
            {
                let escaped = escape_like(cls);
                bound.push(format!("{escaped}%"));
                conds.push(format!("i.class LIKE ?{} ESCAPE '\\'", bound.len()));
            }
            let where_clause = conds.join(" AND ");
            let count_sql = format!("SELECT COUNT(*) FROM items i WHERE {where_clause}");
            let total: i64 =
                c.query_row(&count_sql, rusqlite::params_from_iter(bound.iter()), |r| {
                    r.get(0)
                })?;

            let lim_idx = bound.len() + 1;
            let off_idx = bound.len() + 2;
            let sql = format!(
                "SELECT {PREFIXED_COLUMNS}, 0 AS child_count FROM items i WHERE {where_clause} \
                 ORDER BY i.name COLLATE NOCASE {dir} LIMIT ?{lim_idx} OFFSET ?{off_idx}"
            );
            let lim = if limit <= 0 { 500 } else { limit };
            let off = offset.max(0);
            let mut stmt = c.prepare(&sql)?;
            let params_vec: Vec<rusqlite::types::Value> = bound
                .into_iter()
                .map(rusqlite::types::Value::Text)
                .chain([
                    rusqlite::types::Value::Integer(lim),
                    rusqlite::types::Value::Integer(off),
                ])
                .collect();
            let rows = stmt.query_map(rusqlite::params_from_iter(params_vec), scan_child_row)?;
            let mut out = Vec::with_capacity(lim.clamp(0, 256) as usize);
            for r in rows {
                out.push(r?);
            }
            Ok((out, total))
        })
    }

    pub fn count_children(&self, parent: &str) -> Result<i64, StoreError> {
        self.with_reader(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM items WHERE parent=?1",
                params![parent],
                |r| r.get(0),
            )?;
            Ok(n)
        })
    }

    pub fn count(&self) -> Result<i64, StoreError> {
        self.with_reader(|c| {
            let n: i64 = c.query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))?;
            Ok(n)
        })
    }

    pub fn delete_stale(&self, root_name: &str, scan_gen: i64) -> Result<usize, StoreError> {
        let w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let n = w.execute(
            "DELETE FROM items WHERE root_name=?1 AND seen_gen<>?2",
            params![root_name, scan_gen],
        )?;
        Ok(n)
    }

    pub fn delete_subtree(&self, path: &str) -> Result<usize, StoreError> {
        let (lo, hi) = subtree_range(path);
        let w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let n = w.execute(
            "DELETE FROM items WHERE path=?1 OR (path>=?2 AND path<?3)",
            params![path, lo, hi],
        )?;
        Ok(n)
    }

    /// Returns up to `limit` sync records with `rev > since`, oldest first.
    pub fn sync_changes(
        &self,
        since: i64,
        limit: i64,
    ) -> Result<(SyncState, Vec<SyncRecord>, bool), StoreError> {
        // Use writer with BEGIN IMMEDIATE so first-run epoch creation never hits SQLITE_BUSY upgrade.
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = w.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let state = sync_state(&tx)?;
        let mut recs = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT kind, key, value, rev FROM sync_records WHERE rev > ?1 ORDER BY rev LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![since, limit + 1], |r| {
                let kind: String = r.get(0)?;
                let key: String = r.get(1)?;
                let raw_str: String = r.get(2)?;
                let rev: i64 = r.get(3)?;
                let value = RawValue::from_string(raw_str).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                Ok(SyncRecord {
                    kind,
                    key,
                    value,
                    rev: Some(rev),
                })
            })?;
            for r in rows {
                recs.push(r?);
            }
        }
        let more = recs.len() as i64 > limit;
        if more {
            recs.truncate(limit as usize);
        }
        tx.commit()?;
        Ok((state, recs, more))
    }

    pub fn sync_push(
        &self,
        from: &SyncState,
        recs: &[SyncRecord],
    ) -> Result<SyncState, StoreError> {
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = w.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut state = sync_state(&tx)?;
        if &state != from {
            return Err(StoreError::SyncConflict);
        }
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO sync_records (kind, key, value, rev) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(kind, key) DO UPDATE SET value=excluded.value, rev=excluded.rev",
            )?;
            for r in recs {
                state.rev += 1;
                stmt.execute(params![r.kind, r.key, r.value.get(), state.rev])?;
            }
        }
        let n: i64 = tx.query_row("SELECT COUNT(*) FROM sync_records", [], |r| r.get(0))?;
        if n > MAX_SYNC_RECORDS {
            return Err(StoreError::SyncFull);
        }
        tx.commit()?;
        Ok(state)
    }

    pub fn checkpoint_and_optimize(&self) {
        if let Ok(w) = self.writer.lock() {
            let _ = w.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

fn apply_pragmas(conn: &Connection, is_writer: bool) -> Result<(), StoreError> {
    if is_writer {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;
             PRAGMA journal_size_limit = 8388608;
             PRAGMA cache_size = -1000;
             PRAGMA mmap_size = 16777216;",
        )?;
    } else {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -1000;
             PRAGMA mmap_size = 16777216;",
        )?;
    }
    Ok(())
}

fn repair_probe_states(conn: &Connection) -> Result<(), StoreError> {
    const MARKER: &str = "probe_state_repair_v1";
    let done: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key=?1",
            params![MARKER],
            |r| r.get(0),
        )
        .optional()?;
    if done.is_some() {
        return Ok(());
    }
    conn.execute(
        "UPDATE items SET probed=?1 WHERE is_dir=0 AND probed=?2 AND duration='' AND class LIKE '%videoItem%'",
        params![ProbeState::Pending as i32, ProbeState::Done as i32],
    )?;
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, '1')",
        params![MARKER],
    )?;
    Ok(())
}

fn sync_state(tx: &rusqlite::Transaction<'_>) -> Result<SyncState, StoreError> {
    let mut rand_bytes = [0u8; 16];
    getrandom::fill(&mut rand_bytes).map_err(|e| StoreError::Io(e.to_string()))?;
    let epoch: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
    // Upfront INSERT takes the write lock immediately in WAL mode.
    tx.execute(
        "INSERT OR IGNORE INTO meta (key, value) VALUES ('sync_epoch', ?1)",
        params![epoch],
    )?;
    let (epoch, rev): (String, i64) = tx.query_row(
        "SELECT (SELECT value FROM meta WHERE key='sync_epoch'), \
         (SELECT COALESCE(MAX(rev), 0) FROM sync_records)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(SyncState { epoch, rev })
}

/// Half-open UTF-8-safe key range covering all descendants beneath `path`.
/// `'/'` (0x2F) .. `'0'` (0x30) covers non-ASCII bytes >= 0x80 while excluding `dir0` and `dir-2`.
pub fn subtree_range(path: &str) -> (String, String) {
    if let Some(stripped) = path.strip_suffix('/') {
        (path.to_string(), format!("{stripped}0"))
    } else {
        (format!("{path}/"), format!("{path}0"))
    }
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn is_duplicate_column(err: &rusqlite::Error) -> bool {
    err.to_string().contains("duplicate column name")
}

fn scan_item(row: &Row<'_>) -> rusqlite::Result<Item> {
    Ok(Item {
        path: row.get(0)?,
        parent: row.get(1)?,
        name: row.get(2)?,
        root_name: row.get(3)?,
        is_dir: row.get::<_, i32>(4)? != 0,
        class: row.get(5)?,
        mime: row.get(6)?,
        size: row.get(7)?,
        mtime: row.get(8)?,
        duration: row.get(9)?,
        resolution: row.get(10)?,
        sub_path: row.get(11)?,
        art_path: row.get(12)?,
        has_cover: row.get::<_, i32>(13)? != 0,
        date_added: row.get(14)?,
        probed: ProbeState::from_i32(row.get(15)?),
        seen_gen: row.get(16)?,
    })
}

fn scan_child_row(row: &Row<'_>) -> rusqlite::Result<ChildRow> {
    let item = scan_item(row)?;
    let child_count: i64 = row.get(17)?;
    Ok(ChildRow { item, child_count })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let d = std::env::temp_dir().join(format!("beacon-store-{tag}-{hex}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn rec(kind: &str, key: &str, value: &str) -> SyncRecord {
        SyncRecord {
            kind: kind.into(),
            key: key.into(),
            value: RawValue::from_string(value.into()).unwrap(),
            rev: None,
        }
    }

    #[test]
    fn migration_from_old_schema() {
        let dir = temp_dir("migrate");
        let path = dir.join("beacon.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE items (
                    path TEXT PRIMARY KEY, parent TEXT NOT NULL, name TEXT NOT NULL,
                    root_name TEXT NOT NULL, is_dir INTEGER NOT NULL,
                    class TEXT NOT NULL DEFAULT '', mime TEXT NOT NULL DEFAULT '',
                    size INTEGER NOT NULL DEFAULT 0, mtime INTEGER NOT NULL DEFAULT 0,
                    duration TEXT NOT NULL DEFAULT '', resolution TEXT NOT NULL DEFAULT '',
                    date_added INTEGER NOT NULL DEFAULT 0, seen_gen INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO items(path,parent,name,root_name,is_dir) VALUES('/m/a.mp4','/m','a.mp4','M',0);",
            )
            .unwrap();
        }
        let st = Store::open(&path).unwrap();
        let it = st.get("/m/a.mp4").unwrap();
        assert_eq!(it.sub_path, "");
        assert!(!it.has_cover);
        assert_eq!(it.probed, ProbeState::Pending);
        assert_eq!(st.items_needing_metadata(10).unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn metadata_round_trip_and_probed_flag() {
        let dir = temp_dir("meta");
        let st = Store::open(dir.join("beacon.db")).unwrap();
        st.put(&Item {
            path: "/m/a.mp4".into(),
            parent: "/m".into(),
            name: "a.mp4".into(),
            root_name: "M".into(),
            size: 100,
            mtime: 10,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(st.items_needing_metadata(10).unwrap().len(), 1);
        st.update_metadata(
            "/m/a.mp4",
            &Metadata {
                duration: "1:30:00".into(),
                resolution: "1920x1080".into(),
                sub_path: "/m/a.srt".into(),
                has_cover: true,
                state: ProbeState::Done,
                ..Default::default()
            },
        )
        .unwrap();
        let got = st.get("/m/a.mp4").unwrap();
        assert_eq!(got.duration, "1:30:00");
        assert_eq!(got.resolution, "1920x1080");
        assert_eq!(got.sub_path, "/m/a.srt");
        assert!(got.has_cover);
        assert_eq!(got.probed, ProbeState::Done);
        assert!(st.items_needing_metadata(10).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_requeues_failed_video_probes_once() {
        let dir = temp_dir("repair");
        let path = dir.join("beacon.db");
        {
            let st = Store::open(&path).unwrap();
            st.put(&Item {
                path: "/m/a.mp4".into(),
                parent: "/m".into(),
                name: "a.mp4".into(),
                root_name: "M".into(),
                class: "object.item.videoItem".into(),
                size: 1,
                mtime: 1,
                ..Default::default()
            })
            .unwrap();
            st.put(&Item {
                path: "/m/b.jpg".into(),
                parent: "/m".into(),
                name: "b.jpg".into(),
                root_name: "M".into(),
                class: "object.item.imageItem.photo".into(),
                size: 1,
                mtime: 1,
                ..Default::default()
            })
            .unwrap();
            st.update_metadata(
                "/m/a.mp4",
                &Metadata {
                    state: ProbeState::Done,
                    ..Default::default()
                },
            )
            .unwrap();
            st.update_metadata(
                "/m/b.jpg",
                &Metadata {
                    state: ProbeState::Done,
                    ..Default::default()
                },
            )
            .unwrap();
            st.writer
                .lock()
                .unwrap()
                .execute("DELETE FROM meta WHERE key='probe_state_repair_v1'", [])
                .unwrap();
        }
        let st2 = Store::open(&path).unwrap();
        assert_eq!(st2.get("/m/a.mp4").unwrap().probed, ProbeState::Pending);
        assert_eq!(st2.get("/m/b.jpg").unwrap().probed, ProbeState::Done);
        st2.update_metadata(
            "/m/a.mp4",
            &Metadata {
                state: ProbeState::Failed,
                ..Default::default()
            },
        )
        .unwrap();
        repair_probe_states(&st2.writer.lock().unwrap()).unwrap();
        assert_eq!(st2.get("/m/a.mp4").unwrap().probed, ProbeState::Failed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_preserves_metadata_resets_probe_on_change() {
        let dir = temp_dir("put");
        let st = Store::open(dir.join("beacon.db")).unwrap();
        let mut base = Item {
            path: "/m/a.mp4".into(),
            parent: "/m".into(),
            name: "a.mp4".into(),
            root_name: "M".into(),
            size: 100,
            mtime: 10,
            ..Default::default()
        };
        st.put(&base).unwrap();
        st.update_metadata(
            "/m/a.mp4",
            &Metadata {
                duration: "1:00:00".into(),
                resolution: "1280x720".into(),
                state: ProbeState::Done,
                ..Default::default()
            },
        )
        .unwrap();
        st.put(&base).unwrap();
        let got = st.get("/m/a.mp4").unwrap();
        assert_eq!(got.duration, "1:00:00");
        assert_eq!(got.probed, ProbeState::Done);

        base.size = 200;
        st.put(&base).unwrap();
        let got = st.get("/m/a.mp4").unwrap();
        assert_eq!(got.probed, ProbeState::Pending);
        assert_eq!(got.duration, "1:00:00");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn children_paginates_counts_and_handles_negative_limit() {
        let dir = temp_dir("children");
        let st = Store::open(dir.join("beacon.db")).unwrap();
        st.put(&Item {
            path: "/m".into(),
            parent: ROOT_PARENT.into(),
            name: "m".into(),
            root_name: "M".into(),
            is_dir: true,
            ..Default::default()
        })
        .unwrap();
        for d in ["b-dir", "a-dir"] {
            st.put(&Item {
                path: format!("/m/{d}"),
                parent: "/m".into(),
                name: d.into(),
                root_name: "M".into(),
                is_dir: true,
                ..Default::default()
            })
            .unwrap();
        }
        for n in [
            "e.mp4", "c.mp4", "a.mp4", "g.mp4", "b.mp4", "d.mp4", "f.mp4", "h.mp4",
        ] {
            st.put(&Item {
                path: format!("/m/{n}"),
                parent: "/m".into(),
                name: n.into(),
                root_name: "M".into(),
                ..Default::default()
            })
            .unwrap();
        }
        assert_eq!(st.count_children("/m").unwrap(), 10);
        let p1: Vec<_> = st
            .children("/m", 0, 3, false)
            .unwrap()
            .into_iter()
            .map(|r| r.item.name)
            .collect();
        assert_eq!(p1, vec!["a-dir", "b-dir", "a.mp4"]);
        let p2: Vec<_> = st
            .children("/m", 3, 3, false)
            .unwrap()
            .into_iter()
            .map(|r| r.item.name)
            .collect();
        assert_eq!(p2, vec!["b.mp4", "c.mp4", "d.mp4"]);
        assert!(st.children("/m", 100, 10, false).unwrap().is_empty());
        let desc: Vec<_> = st
            .children("/m", 0, 3, true)
            .unwrap()
            .into_iter()
            .map(|r| r.item.name)
            .collect();
        assert_eq!(desc, vec!["b-dir", "a-dir", "h.mp4"]);
        assert_eq!(st.children("/m", 0, -1, false).unwrap().len(), 10);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn children_reports_child_count() {
        let dir = temp_dir("ccount");
        let st = Store::open(dir.join("beacon.db")).unwrap();
        st.put(&Item {
            path: "/m".into(),
            parent: ROOT_PARENT.into(),
            name: "m".into(),
            root_name: "M".into(),
            is_dir: true,
            ..Default::default()
        })
        .unwrap();
        st.put(&Item {
            path: "/m/sub".into(),
            parent: "/m".into(),
            name: "sub".into(),
            root_name: "M".into(),
            is_dir: true,
            ..Default::default()
        })
        .unwrap();
        for n in ["x.mp4", "y.mp4", "z.mp4"] {
            st.put(&Item {
                path: format!("/m/sub/{n}"),
                parent: "/m/sub".into(),
                name: n.into(),
                root_name: "M".into(),
                ..Default::default()
            })
            .unwrap();
        }
        st.put(&Item {
            path: "/m/loose.mp4".into(),
            parent: "/m".into(),
            name: "loose.mp4".into(),
            root_name: "M".into(),
            ..Default::default()
        })
        .unwrap();
        let rows = st.children("/m", 0, 0, false).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].item.name, "sub");
        assert_eq!(rows[0].child_count, 3);
        assert_eq!(rows[1].child_count, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_subtree_handles_utf8_and_siblings() {
        let dir = temp_dir("subtree");
        let st = Store::open(dir.join("beacon.db")).unwrap();
        let sub = "/m/sub";
        for (p, parent, is_dir) in [
            (sub.to_string(), "/m", true),
            (format!("{sub}/x.mp4"), sub, false),
            (format!("{sub}/deep/y.mp4"), "/m/sub/deep", false),
            (format!("{sub}/Épisode.mp4"), sub, false),
            (format!("{sub}/日本語.mkv"), sub, false),
            ("/m/keep.mp4".to_string(), "/m", false),
            (format!("{sub}0/keep.mp4"), "/m/sub0", false),
            (format!("{sub}-2/keep.mp4"), "/m/sub-2", false),
        ] {
            st.put(&Item {
                path: p,
                parent: parent.into(),
                name: "n".into(),
                root_name: "M".into(),
                is_dir,
                ..Default::default()
            })
            .unwrap();
        }
        assert_eq!(st.delete_subtree(sub).unwrap(), 5);
        for keep in ["/m/keep.mp4", "/m/sub0/keep.mp4", "/m/sub-2/keep.mp4"] {
            assert!(st.get(keep).is_ok(), "sibling {keep} wrongly deleted");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_handles_uri_reserved_chars() {
        let dir = temp_dir("uri").join("data#1?test%dir");
        let st = Store::open(dir.join("beacon.db")).unwrap();
        let mode: String = st
            .writer
            .lock()
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn sync_two_tvs_and_epoch() {
        let dir = temp_dir("sync");
        let s = Store::open(dir.join("a.db")).unwrap();
        let (start, recs, _) = s.sync_changes(0, 10).unwrap();
        assert!(!start.epoch.is_empty());
        assert_eq!(start.rev, 0);
        assert!(recs.is_empty());

        let after_a = s
            .sync_push(
                &start,
                &[
                    rec("settings", "theme", r#""A""#),
                    rec("playback", "f1", r#"{"pos":1}"#),
                ],
            )
            .unwrap();
        assert_eq!(after_a.rev, 2);

        assert!(matches!(
            s.sync_push(&start, &[rec("settings", "theme", r#""B""#)]),
            Err(StoreError::SyncConflict)
        ));

        let after_b = s
            .sync_push(&after_a, &[rec("settings", "theme", "null")])
            .unwrap();
        let (_, recs, more) = s.sync_changes(after_a.rev, 10).unwrap();
        assert!(!more);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].value.get(), "null");
        assert_eq!(recs[0].rev, Some(after_b.rev));

        let (_, p1, more1) = s.sync_changes(0, 1).unwrap();
        assert!(more1);
        assert_eq!(p1.len(), 1);
        let (_, p2, more2) = s.sync_changes(p1[0].rev.unwrap(), 1).unwrap();
        assert!(!more2);
        assert_eq!(p2.len(), 1);
        assert_ne!(p2[0].key, p1[0].key);

        let epoch1 = start.epoch;
        drop(s);
        let s2 = Store::open(dir.join("a.db")).unwrap();
        assert_eq!(s2.sync_changes(0, 1).unwrap().0.epoch, epoch1);
        let sb = Store::open(dir.join("b.db")).unwrap();
        assert_ne!(sb.sync_changes(0, 1).unwrap().0.epoch, epoch1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_matches_title_and_class() {
        let dir = temp_dir("search");
        let st = Store::open(dir.join("beacon.db")).unwrap();
        st.put(&Item {
            path: "/m/Alpha.mp4".into(),
            parent: "/m".into(),
            name: "Alpha.mp4".into(),
            root_name: "M".into(),
            class: "object.item.videoItem".into(),
            ..Default::default()
        })
        .unwrap();
        st.put(&Item {
            path: "/m/Alpha.mp3".into(),
            parent: "/m".into(),
            name: "Alpha.mp3".into(),
            root_name: "M".into(),
            class: "object.item.audioItem.musicTrack".into(),
            ..Default::default()
        })
        .unwrap();
        st.put(&Item {
            path: "/m/Beta.mp4".into(),
            parent: "/m".into(),
            name: "Beta.mp4".into(),
            root_name: "M".into(),
            class: "object.item.videoItem".into(),
            ..Default::default()
        })
        .unwrap();

        let (rows, total) = st
            .search(Some("alpha"), Some("object.item.videoItem"), 0, 10, false)
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows[0].item.name, "Alpha.mp4");
        let _ = fs::remove_dir_all(&dir);
    }
}
