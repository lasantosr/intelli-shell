//! REPL history storage management and initialization.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use reedline::{
    CommandLineSearch, EditCommand, FileBackedHistory, History, HistoryItem, HistoryItemId, HistorySessionId,
    HistoryTimestamp, Reedline, ReedlineError, ReedlineErrorVariants, SearchDirection, SearchFilter, SearchQuery,
};

use super::{CommandOrigin, editor::create_remote_history_item, is_repl_exit_command};
use crate::{
    config::Config,
    errors::AppError,
    model::TargetScope,
    remote::RemoteContext,
    storage::{
        RemoteHistoryCommandFilter, RemoteHistoryDirection, RemoteHistoryEntry, RemoteHistoryQuery, RemoteHistoryStore,
    },
};

/// Checks whether a command should be ignored when saving to remote history.
///
/// Ignores commands with leading whitespace, empty commands, and REPL exit commands.
pub fn should_ignore_in_remote_history(cmd: &str) -> bool {
    cmd.starts_with(char::is_whitespace) || cmd.trim().is_empty() || is_repl_exit_command(cmd)
}

/// Reedline [`History`] adapter backed by [`RemoteHistoryStore`].
pub struct RemoteSqliteHistory {
    store: RemoteHistoryStore,
    session_id: Option<HistorySessionId>,
}

impl RemoteSqliteHistory {
    /// Opens or creates a remote history database at the specified path.
    pub fn open(path: impl AsRef<Path>, scope: TargetScope, max_entries: u32) -> crate::errors::Result<Self> {
        let store = RemoteHistoryStore::open(path, scope, max_entries)?;
        Ok(Self::from_store(store))
    }

    /// Creates an in-memory SQLite history adapter for testing.
    #[cfg(test)]
    pub fn in_memory(scope: TargetScope, max_entries: u32) -> crate::errors::Result<Self> {
        let store = RemoteHistoryStore::in_memory(scope, max_entries)?;
        Ok(Self::from_store(store))
    }

    /// Wraps an existing [`RemoteHistoryStore`] with a fresh Reedline session ID.
    pub fn from_store(store: RemoteHistoryStore) -> Self {
        Self {
            store,
            session_id: Some(HistorySessionId::new(Utc::now().timestamp_millis())),
        }
    }

    /// Checks whether a command line should be persisted in remote history.
    pub fn should_persist(&self, cmd: &str) -> bool {
        self.store.max_entries() > 0 && !cmd.starts_with(char::is_whitespace) && !should_ignore_in_remote_history(cmd)
    }
}

fn map_store_err(err: AppError) -> ReedlineError {
    ReedlineError(ReedlineErrorVariants::IOError(std::io::Error::other(format!(
        "{err:?}"
    ))))
}

fn item_to_entry(item: &HistoryItem, fallback_session_id: Option<HistorySessionId>) -> RemoteHistoryEntry {
    RemoteHistoryEntry {
        id: item.id.map(|i| i.0),
        command_line: item.command_line.clone(),
        start_timestamp_ms: item.start_timestamp.map(|t| t.to_millis()),
        session_id: item.session_id.or(fallback_session_id).map(|s| s.0),
        hostname: item.hostname.clone(),
        cwd: item.cwd.clone(),
        duration_ms: item.duration.map(|d| d.as_millis() as i64),
        exit_status: item.exit_status,
        more_info: item.more_info.as_ref().and_then(|m| serde_json::to_string(m).ok()),
    }
}

fn entry_to_item(entry: RemoteHistoryEntry) -> HistoryItem {
    let start_timestamp = entry.start_timestamp_ms.map(HistoryTimestamp::from_millis);
    let more_info = entry.more_info.as_deref().and_then(|s| serde_json::from_str(s).ok());

    HistoryItem {
        id: entry.id.map(HistoryItemId::new),
        start_timestamp,
        command_line: entry.command_line,
        session_id: entry.session_id.map(HistorySessionId::new),
        hostname: entry.hostname,
        cwd: entry.cwd,
        duration: entry.duration_ms.map(|ms| Duration::from_millis(ms as u64)),
        exit_status: entry.exit_status,
        more_info,
    }
}

fn to_store_query(query: &SearchQuery) -> RemoteHistoryQuery {
    let SearchFilter {
        command_line,
        hostname,
        cwd_exact,
        cwd_prefix,
        exit_successful,
        session,
        ..
    } = &query.filter;

    RemoteHistoryQuery {
        direction: match query.direction {
            SearchDirection::Forward => RemoteHistoryDirection::Forward,
            SearchDirection::Backward => RemoteHistoryDirection::Backward,
        },
        command_line: command_line.as_ref().map(|c| match c {
            CommandLineSearch::Prefix(p) => RemoteHistoryCommandFilter::Prefix(p.clone()),
            CommandLineSearch::Substring(s) => RemoteHistoryCommandFilter::Substring(s.clone()),
            CommandLineSearch::Exact(e) => RemoteHistoryCommandFilter::Exact(e.clone()),
        }),
        hostname: hostname.clone(),
        cwd_exact: cwd_exact.clone(),
        cwd_prefix: cwd_prefix.clone(),
        exit_successful: *exit_successful,
        session_id: session.map(|s| s.0),
        start_time_ms: query.start_time.map(|t| t.to_millis()),
        end_time_ms: query.end_time.map(|t| t.to_millis()),
        start_id: query.start_id.map(|i| i.0),
        end_id: query.end_id.map(|i| i.0),
        limit: query.limit,
    }
}

impl History for RemoteSqliteHistory {
    fn save(&mut self, entry: HistoryItem) -> reedline::Result<HistoryItem> {
        if !self.should_persist(&entry.command_line) {
            return Ok(HistoryItem { id: None, ..entry });
        }

        let store_entry = item_to_entry(&entry, self.session_id);
        let saved = self.store.save(store_entry).map_err(map_store_err)?;

        Ok(HistoryItem {
            id: saved.id.map(HistoryItemId::new),
            command_line: saved.command_line,
            hostname: saved.hostname,
            cwd: saved.cwd,
            ..entry
        })
    }

    fn load(&self, id: HistoryItemId) -> reedline::Result<HistoryItem> {
        self.store.load(id.0).map(entry_to_item).map_err(map_store_err)
    }

    fn count(&self, query: SearchQuery) -> reedline::Result<i64> {
        self.store.count(&to_store_query(&query)).map_err(map_store_err)
    }

    fn search(&self, query: SearchQuery) -> reedline::Result<Vec<HistoryItem>> {
        let entries = self.store.search(&to_store_query(&query)).map_err(map_store_err)?;
        Ok(entries.into_iter().map(entry_to_item).collect())
    }

    fn update(&mut self, id: HistoryItemId, updater: &dyn Fn(HistoryItem) -> HistoryItem) -> reedline::Result<()> {
        let item = self.load(id)?;
        let updated = updater(item);
        let entry = item_to_entry(&updated, self.session_id);
        self.store.update(id.0, &entry).map_err(map_store_err)
    }

    fn delete(&mut self, h: HistoryItemId) -> reedline::Result<()> {
        let deleted = self.store.delete(h.0).map_err(map_store_err)?;
        if !deleted {
            return Err(ReedlineError(ReedlineErrorVariants::OtherHistoryError(
                "Could not find item",
            )));
        }
        Ok(())
    }

    fn clear(&mut self) -> reedline::Result<()> {
        self.store.clear().map_err(map_store_err)
    }

    fn sync(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn session(&self) -> Option<HistorySessionId> {
        // Keep session_id for stamping saved rows, but do not isolate hint searches by session
        None
    }
}

/// Storage mode for remote REPL command history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryMode {
    /// History is persisted to a SQLite database.
    Persistent {
        /// Target database path.
        path: PathBuf,
        /// Maximum number of history entries retained in storage.
        max_entries: u32,
    },
    /// History persistence is disabled; an in-memory buffer is used instead.
    Disabled,
}

/// Determines the history persistence mode based on configuration settings and explicit overrides.
pub fn history_mode(config: &Config, disable: bool) -> HistoryMode {
    if disable || !config.remote.history.enabled || config.remote.history.max_entries == 0 {
        HistoryMode::Disabled
    } else {
        HistoryMode::Persistent {
            path: config.remote_history_path(),
            max_entries: config.remote.history.max_entries,
        }
    }
}

/// Wrapper around a [`History`] backend that filters out commands ignored in remote history.
struct FilteredHistory<H> {
    inner: H,
}

impl<H> FilteredHistory<H> {
    fn new(inner: H) -> Self {
        Self { inner }
    }
}

impl<H: History> History for FilteredHistory<H> {
    fn save(&mut self, entry: HistoryItem) -> reedline::Result<HistoryItem> {
        if should_ignore_in_remote_history(&entry.command_line) {
            return Ok(HistoryItem { id: None, ..entry });
        }
        self.inner.save(entry)
    }

    fn load(&self, id: HistoryItemId) -> reedline::Result<HistoryItem> {
        self.inner.load(id)
    }

    fn count(&self, query: SearchQuery) -> reedline::Result<i64> {
        self.inner.count(query)
    }

    fn search(&self, query: SearchQuery) -> reedline::Result<Vec<HistoryItem>> {
        self.inner.search(query)
    }

    fn update(&mut self, id: HistoryItemId, updater: &dyn Fn(HistoryItem) -> HistoryItem) -> reedline::Result<()> {
        self.inner.update(id, updater)
    }

    fn delete(&mut self, h: HistoryItemId) -> reedline::Result<()> {
        self.inner.delete(h)
    }

    fn clear(&mut self) -> reedline::Result<()> {
        self.inner.clear()
    }

    fn sync(&mut self) -> std::io::Result<()> {
        self.inner.sync()
    }

    fn session(&self) -> Option<HistorySessionId> {
        self.inner.session()
    }
}

/// Thread-safe shared [`History`] handle allowing [`Reedline`] instances to be rebuilt without losing history state.
#[derive(Clone)]
pub(super) struct SharedHistory(Arc<Mutex<Box<dyn History>>>);

impl SharedHistory {
    pub(super) fn new(inner: Box<dyn History>) -> Self {
        Self(Arc::new(Mutex::new(inner)))
    }

    fn lock_err() -> ReedlineError {
        ReedlineError(ReedlineErrorVariants::IOError(std::io::Error::other(
            "history mutex poisoned",
        )))
    }
}

impl History for SharedHistory {
    fn save(&mut self, entry: HistoryItem) -> reedline::Result<HistoryItem> {
        self.0.lock().map_err(|_| Self::lock_err())?.save(entry)
    }

    fn load(&self, id: HistoryItemId) -> reedline::Result<HistoryItem> {
        self.0.lock().map_err(|_| Self::lock_err())?.load(id)
    }

    fn count(&self, query: SearchQuery) -> reedline::Result<i64> {
        self.0.lock().map_err(|_| Self::lock_err())?.count(query)
    }

    fn search(&self, query: SearchQuery) -> reedline::Result<Vec<HistoryItem>> {
        self.0.lock().map_err(|_| Self::lock_err())?.search(query)
    }

    fn update(&mut self, id: HistoryItemId, updater: &dyn Fn(HistoryItem) -> HistoryItem) -> reedline::Result<()> {
        self.0.lock().map_err(|_| Self::lock_err())?.update(id, updater)
    }

    fn delete(&mut self, h: HistoryItemId) -> reedline::Result<()> {
        self.0.lock().map_err(|_| Self::lock_err())?.delete(h)
    }

    fn clear(&mut self) -> reedline::Result<()> {
        self.0.lock().map_err(|_| Self::lock_err())?.clear()
    }

    fn sync(&mut self) -> std::io::Result<()> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("history mutex poisoned"))?
            .sync()
    }

    fn session(&self) -> Option<HistorySessionId> {
        self.0.lock().ok().and_then(|guard| guard.session())
    }
}

fn build_in_memory_history(capacity: usize) -> Box<dyn History> {
    Box::new(FilteredHistory::new(
        FileBackedHistory::new(capacity).unwrap_or_default(),
    ))
}

/// Constructs the [`History`] backend for the remote REPL based on configuration and target scope.
pub fn build_history(config: &Config, scope: TargetScope, disable: bool) -> Box<dyn History> {
    let mode = history_mode(config, disable);
    let capacity = usize::max(1000, config.remote.history.max_entries as usize);
    match mode {
        HistoryMode::Persistent { path, max_entries } => match RemoteSqliteHistory::open(path, scope, max_entries) {
            Ok(hist) => Box::new(hist),
            Err(err) => {
                tracing::warn!("Failed to open remote history database: {err:?}; falling back to in-memory history");
                build_in_memory_history(capacity)
            }
        },
        HistoryMode::Disabled => build_in_memory_history(capacity),
    }
}

/// Records a remote command execution to the line editor's history backend.
///
/// For commands entered directly at the REPL prompt ([`CommandOrigin::ReplLine`]), updates the metadata
/// of the current command context. For commands originating from local subcommands or hotkey TUIs,
/// saves a new [`reedline::HistoryItem`] to persistent storage. For hotkey TUIs, the line editor buffer
/// is additionally cleared.
pub fn record_history(
    editor: &mut Reedline,
    origin: CommandOrigin,
    cmd: &str,
    ctx: &RemoteContext,
    invocation_cwd: &str,
    status: i32,
    elapsed: Duration,
) {
    match origin {
        CommandOrigin::ReplLine => {
            if editor.has_last_command_context() {
                let cwd = invocation_cwd.to_string();
                let host = ctx.host().to_string();
                let status_i64 = status as i64;
                let _ = editor.update_last_command_context(&|mut item| {
                    item.cwd = Some(cwd.clone());
                    item.hostname = Some(host.clone());
                    item.exit_status = Some(status_i64);
                    item.duration = Some(elapsed);
                    item
                });
            }
        }
        CommandOrigin::LocalSubcommand | CommandOrigin::HotkeyTui => {
            if !should_ignore_in_remote_history(cmd) {
                let item = create_remote_history_item(cmd, ctx, invocation_cwd, Some(status as i64), Some(elapsed));
                if let Err(err) = editor.history_mut().save(item) {
                    tracing::warn!("Failed to save remote history entry: {err}");
                }
            }
            if origin == CommandOrigin::HotkeyTui {
                editor.run_edit_commands(&[EditCommand::Clear]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use reedline::{SearchDirection, SearchFilter, SearchQuery};

    use super::*;

    #[test]
    fn test_history_mode_persists_when_enabled_and_non_zero() {
        let mut config = Config::default();
        config.remote.history.enabled = true;
        config.remote.history.max_entries = 500;
        config.data_dir = PathBuf::from("/test/data");

        let mode = history_mode(&config, false);
        assert_eq!(
            mode,
            HistoryMode::Persistent {
                path: PathBuf::from("/test/data/history.db3"),
                max_entries: 500,
            }
        );
    }

    #[test]
    fn test_history_mode_disabled_when_flag_set() {
        let mut config = Config::default();
        config.remote.history.enabled = true;
        config.remote.history.max_entries = 500;

        let mode = history_mode(&config, true);
        assert_eq!(mode, HistoryMode::Disabled);
    }

    #[test]
    fn test_history_mode_disabled_when_config_disabled() {
        let mut config = Config::default();
        config.remote.history.enabled = false;
        config.remote.history.max_entries = 500;

        let mode = history_mode(&config, false);
        assert_eq!(mode, HistoryMode::Disabled);
    }

    #[test]
    fn test_history_mode_disabled_when_zero_capacity() {
        let mut config = Config::default();
        config.remote.history.enabled = true;
        config.remote.history.max_entries = 0;

        let mode = history_mode(&config, false);
        assert_eq!(mode, HistoryMode::Disabled);
    }

    #[test]
    fn test_record_history_repl_line() {
        let mut editor = Reedline::create().with_history(Box::new(FileBackedHistory::new(50).unwrap()));
        let mut ctx = RemoteContext::mock("test@host:22");
        ctx.set_cwd("/var/log".to_string());

        // Without last command context (simulated start of session)
        record_history(
            &mut editor,
            CommandOrigin::ReplLine,
            "echo 1",
            &ctx,
            "/var/log",
            0,
            Duration::from_millis(50),
        );
    }

    #[test]
    fn test_record_history_local_subcommand() {
        let mut editor = Reedline::create().with_history(Box::new(FileBackedHistory::new(50).unwrap()));
        let mut ctx = RemoteContext::mock("test@host:22");
        ctx.set_cwd("/home/user".to_string());

        editor.run_edit_commands(&[EditCommand::InsertString("stale buffer".to_string())]);

        record_history(
            &mut editor,
            CommandOrigin::LocalSubcommand,
            "git status",
            &ctx,
            "/home/user",
            0,
            Duration::from_millis(120),
        );

        // Buffer should NOT be cleared for LocalSubcommand
        assert_eq!(editor.current_buffer_contents(), "stale buffer");

        // Command should be in history
        let query = SearchQuery {
            direction: SearchDirection::Backward,
            start_time: None,
            end_time: None,
            start_id: None,
            end_id: None,
            limit: Some(10),
            filter: SearchFilter::anything(None),
        };
        let items = editor.history().search(query).unwrap();
        assert!(items.iter().any(|it| it.command_line == "git status"));
    }

    #[test]
    fn test_record_history_hotkey_tui() {
        let mut editor = Reedline::create().with_history(Box::new(FileBackedHistory::new(50).unwrap()));
        let mut ctx = RemoteContext::mock("test@host:22");
        ctx.set_cwd("/home/user".to_string());

        editor.run_edit_commands(&[EditCommand::InsertString("unexecuted cmd".to_string())]);

        record_history(
            &mut editor,
            CommandOrigin::HotkeyTui,
            "docker ps",
            &ctx,
            "/home/user",
            0,
            Duration::from_millis(80),
        );

        // HotkeyTui MUST additionally clear the buffer
        assert_eq!(editor.current_buffer_contents(), "");

        // Command should be in history
        let query = SearchQuery {
            direction: SearchDirection::Backward,
            start_time: None,
            end_time: None,
            start_id: None,
            end_id: None,
            limit: Some(10),
            filter: SearchFilter::anything(None),
        };
        let items = editor.history().search(query).unwrap();
        assert!(items.iter().any(|it| it.command_line == "docker ps"));
    }

    #[test]
    fn test_record_history_preserves_invocation_cwd_after_directory_change() {
        let mut ctx = RemoteContext::mock("test@host:22");
        ctx.set_cwd("/home/user".to_string());
        let history = RemoteSqliteHistory::in_memory(TargetScope::ssh("test@host:22").unwrap(), 50).unwrap();
        let mut editor = Reedline::create().with_history(Box::new(history));

        let invocation_cwd = ctx.cwd().to_string();

        // Simulate a command changing directory to /var/log
        ctx.set_cwd("/var/log".to_string());

        record_history(
            &mut editor,
            CommandOrigin::LocalSubcommand,
            "cd /var/log",
            &ctx,
            &invocation_cwd,
            0,
            Duration::from_millis(10),
        );

        let query = SearchQuery {
            direction: SearchDirection::Backward,
            start_time: None,
            end_time: None,
            start_id: None,
            end_id: None,
            limit: Some(10),
            filter: SearchFilter::anything(None),
        };
        let items = editor.history().search(query).unwrap();
        let item = items.iter().find(|it| it.command_line == "cd /var/log").unwrap();
        assert_eq!(item.cwd.as_deref(), Some("/home/user"));
    }

    #[test]
    fn test_remote_sqlite_history_should_persist_rules() {
        let history = RemoteSqliteHistory::in_memory(TargetScope::ssh("test@host:22").unwrap(), 10).unwrap();
        assert!(history.should_persist("ls -la"));
        assert!(!history.should_persist(""));
        assert!(!history.should_persist("  secret_cmd"));
        assert!(!history.should_persist("exit"));
        assert!(!history.should_persist("quit"));
        assert!(!history.should_persist("logout"));
        assert!(history.should_persist("intelli-shell search"));
        assert!(!history.should_persist("  intelli-shell search"));

        let zero_history = RemoteSqliteHistory::in_memory(TargetScope::ssh("test@host:22").unwrap(), 0).unwrap();
        assert!(!zero_history.should_persist("ls -la"));
    }

    #[test]
    fn test_remote_sqlite_history_more_info_round_trip() {
        let mut history = RemoteSqliteHistory::in_memory(TargetScope::ssh("test@host:22").unwrap(), 10).unwrap();
        let mut item = HistoryItem::from_command_line("echo hi");
        item.more_info = Some(reedline::IgnoreAllExtraInfo);
        let saved = history.save(item).unwrap();
        let loaded = history.load(saved.id.unwrap()).unwrap();
        assert_eq!(loaded.more_info, Some(reedline::IgnoreAllExtraInfo));
    }

    #[test]
    fn test_should_ignore_in_remote_history() {
        assert!(should_ignore_in_remote_history(""));
        assert!(should_ignore_in_remote_history("   "));
        assert!(should_ignore_in_remote_history("  ls"));
        assert!(should_ignore_in_remote_history("\tls"));
        assert!(should_ignore_in_remote_history("exit"));
        assert!(should_ignore_in_remote_history("quit"));
        assert!(should_ignore_in_remote_history("logout"));
        assert!(!should_ignore_in_remote_history("intelli-shell"));
        assert!(!should_ignore_in_remote_history("intelli-shell search"));
        assert!(!should_ignore_in_remote_history("ls -la"));
        assert!(!should_ignore_in_remote_history("cargo build"));
        assert!(!should_ignore_in_remote_history("git commit -m 'feat: test'"));
    }

    #[test]
    fn test_record_history_file_backed_skips_ignored_commands() {
        let mut editor = Reedline::create().with_history(Box::new(FileBackedHistory::new(50).unwrap()));
        let ctx = RemoteContext::mock("test@host:22");

        for ignored in [" secret", "exit"] {
            record_history(
                &mut editor,
                CommandOrigin::HotkeyTui,
                ignored,
                &ctx,
                "/tmp",
                0,
                Duration::from_millis(5),
            );
        }
        record_history(
            &mut editor,
            CommandOrigin::HotkeyTui,
            "echo ok",
            &ctx,
            "/tmp",
            0,
            Duration::from_millis(5),
        );

        let query = SearchQuery {
            direction: SearchDirection::Backward,
            start_time: None,
            end_time: None,
            start_id: None,
            end_id: None,
            limit: Some(10),
            filter: SearchFilter::anything(None),
        };
        let items = editor.history().search(query).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].command_line, "echo ok");
    }

    #[test]
    fn test_remote_sqlite_history_save_trims_and_updates_without_unique_conflict() {
        let mut history =
            RemoteSqliteHistory::in_memory(crate::model::TargetScope::ssh("test@host:22").unwrap(), 100).unwrap();

        let first = history
            .save(HistoryItem::from_command_line("ls -la".to_string()))
            .unwrap();
        assert_eq!(first.command_line, "ls -la");

        let saved_untrimmed = history
            .save(HistoryItem::from_command_line("ls -la   ".to_string()))
            .unwrap();
        assert_eq!(saved_untrimmed.command_line, "ls -la");

        let id = saved_untrimmed.id.expect("saved item should have id");
        history
            .update(id, &|mut item| {
                item.exit_status = Some(0);
                item.command_line = "ls -la   ".to_string();
                item
            })
            .unwrap();

        let loaded = history.load(id).unwrap();
        assert_eq!(loaded.command_line, "ls -la");
        assert_eq!(loaded.exit_status, Some(0));
    }

    #[test]
    fn test_build_history_disabled_filters_ignored_commands() {
        let mut config = Config::default();
        config.remote.history.enabled = false;

        for disable_flag in [true, false] {
            let mut history = build_history(&config, TargetScope::ssh("test@host:22").unwrap(), disable_flag);

            for ignored in ["", "   ", " secret_cmd", "\tsecret_cmd", "exit", "quit", "logout"] {
                let saved = history.save(HistoryItem::from_command_line(ignored)).unwrap();
                assert!(
                    saved.id.is_none(),
                    "Ignored command {ignored:?} should not be assigned a history id in --no-history mode"
                );
            }

            let saved_ok = history.save(HistoryItem::from_command_line("ls -la")).unwrap();
            assert!(saved_ok.id.is_some());
            let saved_ok2 = history.save(HistoryItem::from_command_line("cargo test")).unwrap();
            assert!(saved_ok2.id.is_some());
            let saved_ok3 = history
                .save(HistoryItem::from_command_line("intelli-shell search"))
                .unwrap();
            assert!(saved_ok3.id.is_some());

            let query = SearchQuery {
                direction: SearchDirection::Backward,
                start_time: None,
                end_time: None,
                start_id: None,
                end_id: None,
                limit: Some(10),
                filter: SearchFilter::anything(None),
            };
            let items = history.search(query).unwrap();
            let cmds: Vec<&str> = items.iter().map(|it| it.command_line.as_str()).collect();
            assert_eq!(cmds, vec!["intelli-shell search", "cargo test", "ls -la"]);
        }
    }

    #[test]
    fn test_remote_sqlite_history_hints_suggest_commands_from_prior_sessions() {
        use reedline::{CwdAwareHinter, DefaultHinter, Hinter};

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("history.db3");
        let scope = TargetScope::ssh("test@host:22").unwrap();

        {
            let mut session1 = RemoteSqliteHistory::open(&db_path, scope.clone(), 100).unwrap();
            let mut item = HistoryItem::from_command_line("docker compose logs -f api");
            item.cwd = Some("/app".to_string());
            session1.save(item).unwrap();
        }

        std::thread::sleep(Duration::from_millis(5));
        let session2 = RemoteSqliteHistory::open(&db_path, scope, 100).unwrap();

        let mut default_hinter = DefaultHinter::default();
        let default_hint = default_hinter.handle("dock", 4, &session2, false, "/app");
        assert_eq!(default_hint, "er compose logs -f api");

        let mut cwd_hinter = CwdAwareHinter::default();
        let cwd_hint = cwd_hinter.handle("dock", 4, &session2, false, "/app");
        assert_eq!(cwd_hint, "er compose logs -f api");
    }
}
