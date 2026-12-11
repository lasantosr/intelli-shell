//! Pure SQLite-backed persistence for remote command history, scoped per target execution environment.

use std::{path::Path, time::Duration};

use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, ToSql, params};

use crate::{errors::Result, model::TargetScope};

/// Stored remote command history entry, independent of any line-editor representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHistoryEntry {
    pub id: Option<i64>,
    pub command_line: String,
    pub start_timestamp_ms: Option<i64>,
    pub session_id: Option<i64>,
    pub hostname: Option<String>,
    pub cwd: Option<String>,
    pub duration_ms: Option<i64>,
    pub exit_status: Option<i64>,
    pub more_info: Option<String>,
}

/// Command-line matching filter for [`RemoteHistoryQuery`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteHistoryCommandFilter {
    Prefix(String),
    Substring(String),
    Exact(String),
}

/// Ordering direction for [`RemoteHistoryQuery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteHistoryDirection {
    Forward,
    Backward,
}

/// Query parameters for counting or searching remote history entries in [`RemoteHistoryStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHistoryQuery {
    pub direction: RemoteHistoryDirection,
    pub command_line: Option<RemoteHistoryCommandFilter>,
    pub hostname: Option<String>,
    pub cwd_exact: Option<String>,
    pub cwd_prefix: Option<String>,
    pub exit_successful: Option<bool>,
    pub session_id: Option<i64>,
    pub start_time_ms: Option<i64>,
    pub end_time_ms: Option<i64>,
    pub start_id: Option<i64>,
    pub end_id: Option<i64>,
    pub limit: Option<i64>,
}

/// A SQLite-backed history store that scopes command history to a target execution environment
/// (`TargetScope`), with automatic recency deduplication and capacity bounds.
pub struct RemoteHistoryStore {
    conn: Connection,
    scope: TargetScope,
    scope_key: String,
    max_entries: u32,
}

impl RemoteHistoryStore {
    /// Opens or creates a remote history database at the specified path.
    pub fn open(path: impl AsRef<Path>, scope: TargetScope, max_entries: u32) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;

        Self::from_connection(conn, scope, max_entries)
    }

    /// Creates an in-memory SQLite history store for testing.
    #[cfg(test)]
    pub fn in_memory(scope: TargetScope, max_entries: u32) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, scope, max_entries)
    }

    /// Initializes PRAGMAs, creates tables/indexes, and constructs the [`RemoteHistoryStore`].
    pub fn from_connection(conn: Connection, scope: TargetScope, max_entries: u32) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "wal")?;
        conn.pragma_update(None, "synchronous", "normal")?;
        conn.pragma_update(None, "foreign_keys", "on")?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS remote_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                scope TEXT NOT NULL,
                command_line TEXT NOT NULL,
                start_timestamp INTEGER,
                session_id INTEGER,
                hostname TEXT,
                cwd TEXT,
                duration_ms INTEGER,
                exit_status INTEGER,
                more_info TEXT,
                last_used_at INTEGER NOT NULL,
                UNIQUE(scope, command_line)
            ) STRICT;
            CREATE INDEX IF NOT EXISTS idx_remote_history_scope_id ON remote_history(scope, id DESC);
            "#,
        )?;

        let scope_key = scope.as_storage_key();

        Ok(Self {
            conn,
            scope,
            scope_key,
            max_entries,
        })
    }

    /// Returns the target execution scope associated with this history store.
    pub fn scope(&self) -> &TargetScope {
        &self.scope
    }

    /// Returns the maximum capacity of history entries retained per target scope.
    pub fn max_entries(&self) -> u32 {
        self.max_entries
    }

    /// Saves a history entry scoped to the target destination, performing deduplication
    /// and oldest-first capacity eviction.
    pub fn save(&mut self, entry: RemoteHistoryEntry) -> Result<RemoteHistoryEntry> {
        if self.max_entries == 0 || entry.command_line.trim().is_empty() {
            return Ok(RemoteHistoryEntry { id: None, ..entry });
        }

        let trimmed = entry.command_line.trim();
        let now_ms = Utc::now().timestamp_millis();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let (hostname, cwd) =
            Self::merge_existing_metadata(&tx, &self.scope_key, trimmed, entry.hostname.clone(), entry.cwd.clone())?;

        let start_timestamp = entry.start_timestamp_ms.unwrap_or(now_ms);

        let mut row = HistoryRow::from_entry(&entry, self.scope_key.clone(), now_ms);
        row.command_line = trimmed.to_string();
        row.start_timestamp = Some(start_timestamp);
        row.hostname = hostname.clone();
        row.cwd = cwd.clone();

        let id = Self::upsert(&tx, &row)?;
        Self::evict_overflow(&tx, &self.scope_key, self.max_entries)?;
        tx.commit()?;

        Ok(RemoteHistoryEntry {
            id: Some(id),
            command_line: row.command_line,
            hostname,
            cwd,
            ..entry
        })
    }

    /// Loads a specific history entry by its monotonic row ID within the current scope.
    pub fn load(&self, id: i64) -> Result<RemoteHistoryEntry> {
        let entry = self.conn.query_row(
            r#"
            SELECT id, command_line, start_timestamp, session_id, hostname, cwd, duration_ms, exit_status, more_info
            FROM remote_history
            WHERE scope = ?1 AND id = ?2
            "#,
            params![&self.scope_key, id],
            deserialize_row,
        )?;
        Ok(entry)
    }

    /// Counts history entries matching the given [`RemoteHistoryQuery`] within the current scope.
    pub fn count(&self, query: &RemoteHistoryQuery) -> Result<i64> {
        if let Some(limit) = query.limit
            && limit <= 0
        {
            return Ok(0);
        }

        let (sql, params_vec) = construct_query(&self.scope_key, query, "coalesce(count(*), 0)", false);
        let params_refs: Vec<&dyn ToSql> = params_vec.iter().map(|b| b.as_ref()).collect();
        let total: i64 = self.conn.query_row(&sql, params_refs.as_slice(), |r| r.get(0))?;
        Ok(match query.limit {
            Some(limit) => total.min(limit.max(0)),
            None => total,
        })
    }

    /// Searches history entries matching the given [`RemoteHistoryQuery`] within the current scope.
    pub fn search(&self, query: &RemoteHistoryQuery) -> Result<Vec<RemoteHistoryEntry>> {
        if let Some(limit) = query.limit
            && limit <= 0
        {
            return Ok(Vec::new());
        }

        let (sql, params_vec) = construct_query(
            &self.scope_key,
            query,
            "id, command_line, start_timestamp, session_id, hostname, cwd, duration_ms, exit_status, more_info",
            true,
        );
        let params_refs: Vec<&dyn ToSql> = params_vec.iter().map(|b| b.as_ref()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let items = stmt
            .query_map(params_refs.as_slice(), deserialize_row)?
            .collect::<rusqlite::Result<Vec<RemoteHistoryEntry>>>()?;
        Ok(items)
    }

    /// Updates an existing history entry by ID.
    pub fn update(&mut self, id: i64, entry: &RemoteHistoryEntry) -> Result<()> {
        let now_ms = Utc::now().timestamp_millis();
        let mut row = HistoryRow::from_entry(entry, self.scope_key.clone(), now_ms);
        row.command_line = row.command_line.trim().to_string();

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM remote_history WHERE scope = ?1 AND command_line = ?2 AND id != ?3",
            params![&row.scope, &row.command_line, id],
        )?;
        tx.execute(
            r#"
            UPDATE remote_history SET
                command_line = ?1,
                start_timestamp = ?2,
                session_id = ?3,
                hostname = ?4,
                cwd = ?5,
                duration_ms = ?6,
                exit_status = ?7,
                more_info = ?8
            WHERE scope = ?9 AND id = ?10
            "#,
            params![
                &row.command_line,
                row.start_timestamp,
                row.session_id,
                &row.hostname,
                &row.cwd,
                row.duration_ms,
                row.exit_status,
                &row.more_info,
                &row.scope,
                id,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Deletes a specific history entry by ID within the current scope.
    ///
    /// Returns `true` if a matching entry was deleted, or `false` if not found.
    pub fn delete(&mut self, id: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM remote_history WHERE scope = ?1 AND id = ?2",
            params![&self.scope_key, id],
        )?;
        Ok(changed > 0)
    }

    /// Clears all history entries associated with the current target scope.
    pub fn clear(&mut self) -> Result<()> {
        self.conn
            .execute("DELETE FROM remote_history WHERE scope = ?1", params![&self.scope_key])?;
        Ok(())
    }

    /// Preserves existing hostname and working directory metadata if missing on incoming entry.
    fn merge_existing_metadata(
        tx: &Connection,
        scope: &str,
        cmd: &str,
        hostname: Option<String>,
        cwd: Option<String>,
    ) -> Result<(Option<String>, Option<String>)> {
        if hostname.is_some() && cwd.is_some() {
            return Ok((hostname, cwd));
        }

        let existing: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT hostname, cwd FROM remote_history WHERE scope = ?1 AND command_line = ?2",
                params![scope, cmd],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        match existing {
            Some((h, c)) => Ok((hostname.or(h), cwd.or(c))),
            None => Ok((hostname, cwd)),
        }
    }

    /// Inserts or replaces a history row, moving re-run commands to the newest autoincrement ID.
    fn upsert(tx: &Connection, row: &HistoryRow) -> Result<i64> {
        tx.execute(
            "DELETE FROM remote_history WHERE scope = ?1 AND command_line = ?2",
            params![&row.scope, &row.command_line],
        )?;

        tx.execute(
            r#"
            INSERT INTO remote_history (
                scope, command_line, start_timestamp, session_id, hostname, cwd, duration_ms, exit_status, more_info, last_used_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
            )
            "#,
            params![
                &row.scope,
                &row.command_line,
                row.start_timestamp,
                row.session_id,
                &row.hostname,
                &row.cwd,
                row.duration_ms,
                row.exit_status,
                &row.more_info,
                row.last_used_at,
            ],
        )?;

        Ok(tx.last_insert_rowid())
    }

    /// Evicts entries exceeding capacity limit for the given scope, oldest first.
    pub(crate) fn evict_overflow(tx: &Connection, scope: &str, max: u32) -> Result<()> {
        let max_i64 = i64::from(max);
        tx.execute(
            r#"
            DELETE FROM remote_history
            WHERE scope = ?1 AND id IN (
                SELECT id FROM remote_history
                WHERE scope = ?1
                ORDER BY id DESC
                LIMIT -1 OFFSET ?2
            )
            "#,
            params![scope, max_i64],
        )?;
        Ok(())
    }
}

/// Constructs a parameterized SQL query string and parameter bindings from a [`RemoteHistoryQuery`].
pub(crate) fn construct_query(
    scope_key: &str,
    query: &RemoteHistoryQuery,
    select_fields: &str,
    include_limit: bool,
) -> (String, Vec<Box<dyn ToSql>>) {
    let mut wheres = vec!["scope = ?".to_string()];
    let mut params: Vec<Box<dyn ToSql>> = vec![Box::new(scope_key.to_string())];

    let is_asc = match query.direction {
        RemoteHistoryDirection::Forward => true,
        RemoteHistoryDirection::Backward => false,
    };

    if let Some(cmd_search) = &query.command_line {
        match cmd_search {
            RemoteHistoryCommandFilter::Prefix(prefix) => {
                if !prefix.is_empty() {
                    wheres.push("instr(command_line, ?) == 1".to_string());
                    params.push(Box::new(prefix.clone()));
                }
            }
            RemoteHistoryCommandFilter::Substring(sub) => {
                if !sub.is_empty() {
                    wheres.push("instr(command_line, ?) >= 1".to_string());
                    params.push(Box::new(sub.clone()));
                }
            }
            RemoteHistoryCommandFilter::Exact(exact) => {
                wheres.push("command_line = ?".to_string());
                params.push(Box::new(exact.clone()));
            }
        }
    }

    if let Some(hostname) = &query.hostname {
        wheres.push("hostname = ?".to_string());
        params.push(Box::new(hostname.clone()));
    }

    if let Some(cwd) = &query.cwd_exact {
        wheres.push("cwd = ?".to_string());
        params.push(Box::new(cwd.clone()));
    }

    if let Some(cwd_prefix) = &query.cwd_prefix
        && !cwd_prefix.is_empty()
    {
        wheres.push("instr(cwd, ?) == 1".to_string());
        params.push(Box::new(cwd_prefix.clone()));
    }

    if let Some(exit_successful) = query.exit_successful {
        if exit_successful {
            wheres.push("exit_status = 0".to_string());
        } else {
            wheres.push("exit_status != 0".to_string());
        }
    }

    if let Some(session_id) = query.session_id {
        wheres.push("session_id = ?".to_string());
        params.push(Box::new(session_id));
    }

    if let Some(start_ms) = query.start_time_ms {
        wheres.push(if is_asc {
            "start_timestamp >= ?".to_string()
        } else {
            "start_timestamp <= ?".to_string()
        });
        params.push(Box::new(start_ms));
    }

    if let Some(end_ms) = query.end_time_ms {
        wheres.push(if is_asc {
            "start_timestamp <= ?".to_string()
        } else {
            "start_timestamp >= ?".to_string()
        });
        params.push(Box::new(end_ms));
    }

    if let Some(start_id) = query.start_id {
        wheres.push(if is_asc {
            "id > ?".to_string()
        } else {
            "id < ?".to_string()
        });
        params.push(Box::new(start_id));
    }

    if let Some(end_id) = query.end_id {
        wheres.push(if is_asc {
            "id <= ?".to_string()
        } else {
            "id >= ?".to_string()
        });
        params.push(Box::new(end_id));
    }

    let order_clause = if is_asc { "ORDER BY id ASC" } else { "ORDER BY id DESC" };

    let limit_clause = match query.limit {
        Some(l) if include_limit => {
            params.push(Box::new(l));
            "LIMIT ?".to_string()
        }
        _ => String::new(),
    };

    let where_str = wheres.join(" AND ");
    let sql = format!("SELECT {select_fields} FROM remote_history WHERE {where_str} {order_clause} {limit_clause}");
    (sql, params)
}

/// Internal SQL-facing representation of a history row in the `remote_history` table.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryRow {
    id: Option<i64>,
    scope: String,
    command_line: String,
    start_timestamp: Option<i64>,
    session_id: Option<i64>,
    hostname: Option<String>,
    cwd: Option<String>,
    duration_ms: Option<i64>,
    exit_status: Option<i64>,
    more_info: Option<String>,
    last_used_at: i64,
}

impl HistoryRow {
    fn from_entry(entry: &RemoteHistoryEntry, scope: String, last_used_at: i64) -> Self {
        Self {
            id: entry.id,
            scope,
            command_line: entry.command_line.clone(),
            start_timestamp: entry.start_timestamp_ms,
            session_id: entry.session_id,
            hostname: entry.hostname.clone(),
            cwd: entry.cwd.clone(),
            duration_ms: entry.duration_ms,
            exit_status: entry.exit_status,
            more_info: entry.more_info.clone(),
            last_used_at,
        }
    }

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: Some(row.get(0)?),
            scope: String::new(),
            command_line: row.get(1)?,
            start_timestamp: row.get(2)?,
            session_id: row.get(3)?,
            hostname: row.get(4)?,
            cwd: row.get(5)?,
            duration_ms: row.get(6)?,
            exit_status: row.get(7)?,
            more_info: row.get(8)?,
            last_used_at: 0,
        })
    }

    fn into_entry(self) -> RemoteHistoryEntry {
        RemoteHistoryEntry {
            id: self.id,
            command_line: self.command_line,
            start_timestamp_ms: self.start_timestamp,
            session_id: self.session_id,
            hostname: self.hostname,
            cwd: self.cwd,
            duration_ms: self.duration_ms,
            exit_status: self.exit_status,
            more_info: self.more_info,
        }
    }
}

fn deserialize_row(row: &Row<'_>) -> rusqlite::Result<RemoteHistoryEntry> {
    HistoryRow::from_row(row).map(HistoryRow::into_entry)
}

#[cfg(test)]
mod tests;
