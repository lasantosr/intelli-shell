use pretty_assertions::assert_eq;

use super::*;

fn entry(cmd: &str) -> RemoteHistoryEntry {
    RemoteHistoryEntry {
        id: None,
        command_line: cmd.to_string(),
        start_timestamp_ms: None,
        session_id: None,
        hostname: None,
        cwd: None,
        duration_ms: None,
        exit_status: None,
        more_info: None,
    }
}

fn query_all(direction: RemoteHistoryDirection) -> RemoteHistoryQuery {
    RemoteHistoryQuery {
        direction,
        command_line: None,
        hostname: None,
        cwd_exact: None,
        cwd_prefix: None,
        exit_successful: None,
        session_id: None,
        start_time_ms: None,
        end_time_ms: None,
        start_id: None,
        end_id: None,
        limit: None,
    }
}

#[test]
fn test_remote_history_store_save_and_search() -> Result<()> {
    let scope = TargetScope::ssh("alice@server-a").unwrap();
    let mut store = RemoteHistoryStore::in_memory(scope, 10)?;

    let saved1 = store.save(entry("echo 1"))?;
    let saved2 = store.save(entry("echo 2"))?;
    let saved3 = store.save(entry("echo 3"))?;

    assert!(saved1.id.unwrap() < saved2.id.unwrap());
    assert!(saved2.id.unwrap() < saved3.id.unwrap());

    let results = store.search(&query_all(RemoteHistoryDirection::Backward))?;
    let cmds: Vec<&str> = results.iter().map(|i| i.command_line.as_str()).collect();
    assert_eq!(cmds, vec!["echo 3", "echo 2", "echo 1"]);

    let fwd_results = store.search(&query_all(RemoteHistoryDirection::Forward))?;
    let fwd_cmds: Vec<&str> = fwd_results.iter().map(|i| i.command_line.as_str()).collect();
    assert_eq!(fwd_cmds, vec!["echo 1", "echo 2", "echo 3"]);

    Ok(())
}

#[test]
fn test_remote_history_store_deduplication_moves_to_newest() -> Result<()> {
    let scope = TargetScope::ssh("alice@server-a").unwrap();
    let mut store = RemoteHistoryStore::in_memory(scope, 10)?;

    store.save(entry("first"))?;
    store.save(entry("second"))?;
    store.save(entry("third"))?;

    // Re-saving "first" should make it the newest entry with the highest ID
    store.save(entry("first"))?;

    let results = store.search(&query_all(RemoteHistoryDirection::Backward))?;
    let cmds: Vec<&str> = results.iter().map(|i| i.command_line.as_str()).collect();
    assert_eq!(cmds, vec!["first", "third", "second"]);

    assert_eq!(store.count(&query_all(RemoteHistoryDirection::Backward))?, 3);

    Ok(())
}

#[test]
fn test_remote_history_store_prefix_and_substring_search() -> Result<()> {
    let scope = TargetScope::ssh("bob@server-b").unwrap();
    let mut store = RemoteHistoryStore::in_memory(scope, 10)?;

    store.save(entry("git status"))?;
    store.save(entry("git commit -m 'init'"))?;
    store.save(entry("cargo build"))?;
    store.save(entry("git push origin main"))?;

    let prefix_query = RemoteHistoryQuery {
        command_line: Some(RemoteHistoryCommandFilter::Prefix("git".to_string())),
        ..query_all(RemoteHistoryDirection::Backward)
    };
    let prefix_results = store.search(&prefix_query)?;
    let prefix_cmds: Vec<&str> = prefix_results.iter().map(|i| i.command_line.as_str()).collect();
    assert_eq!(
        prefix_cmds,
        vec!["git push origin main", "git commit -m 'init'", "git status"]
    );

    let sub_query = RemoteHistoryQuery {
        command_line: Some(RemoteHistoryCommandFilter::Substring("build".to_string())),
        ..query_all(RemoteHistoryDirection::Backward)
    };
    let sub_results = store.search(&sub_query)?;
    assert_eq!(sub_results.len(), 1);
    assert_eq!(sub_results[0].command_line, "cargo build");

    Ok(())
}

#[test]
fn test_remote_history_store_scope_isolation() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let db_path = temp_dir.path().join("history.db3");

    let mut store_a = RemoteHistoryStore::open(&db_path, TargetScope::ssh("user@hostA").unwrap(), 10)?;
    let mut store_b = RemoteHistoryStore::open(&db_path, TargetScope::ssh("user@hostB").unwrap(), 10)?;

    store_a.save(entry("ls /hostA"))?;
    store_b.save(entry("ls /hostB"))?;

    let res_a = store_a.search(&query_all(RemoteHistoryDirection::Backward))?;
    let res_b = store_b.search(&query_all(RemoteHistoryDirection::Backward))?;

    assert_eq!(res_a.len(), 1);
    assert_eq!(res_a[0].command_line, "ls /hostA");

    assert_eq!(res_b.len(), 1);
    assert_eq!(res_b[0].command_line, "ls /hostB");

    Ok(())
}

#[test]
fn test_remote_history_store_eviction_at_max_entries() -> Result<()> {
    let scope = TargetScope::ssh("alice@server-a").unwrap();
    let mut store = RemoteHistoryStore::in_memory(scope, 3)?;

    for i in 1..=5 {
        store.save(entry(&format!("cmd {i}")))?;
    }

    let results = store.search(&query_all(RemoteHistoryDirection::Backward))?;
    let cmds: Vec<&str> = results.iter().map(|i| i.command_line.as_str()).collect();
    assert_eq!(cmds, vec!["cmd 5", "cmd 4", "cmd 3"]);

    Ok(())
}

#[test]
fn test_remote_history_store_load_update_delete_clear() -> Result<()> {
    let scope = TargetScope::ssh("alice@server-a").unwrap();
    let mut store = RemoteHistoryStore::in_memory(scope, 10)?;

    let saved = store.save(entry("initial cmd"))?;
    let id = saved.id.unwrap();

    let loaded = store.load(id)?;
    assert_eq!(loaded.command_line, "initial cmd");

    let mut updated = loaded.clone();
    updated.exit_status = Some(0);
    updated.cwd = Some("/app".to_string());
    store.update(id, &updated)?;

    let reloaded = store.load(id)?;
    assert_eq!(reloaded.exit_status, Some(0));
    assert_eq!(reloaded.cwd.as_deref(), Some("/app"));

    assert!(store.delete(id)?);
    assert!(!store.delete(id)?);

    store.save(entry("another"))?;
    store.clear()?;
    assert_eq!(store.count(&query_all(RemoteHistoryDirection::Backward))?, 0);

    Ok(())
}

#[test]
fn test_remote_history_store_preserves_metadata_on_rerun() -> Result<()> {
    let scope = TargetScope::ssh("alice@server-a").unwrap();
    let mut store = RemoteHistoryStore::in_memory(scope, 10)?;

    let mut first = entry("ls -la");
    first.hostname = Some("server-a".to_string());
    first.cwd = Some("/var/log".to_string());
    store.save(first)?;

    let rerun = store.save(entry("ls -la"))?;
    assert_eq!(rerun.hostname.as_deref(), Some("server-a"));
    assert_eq!(rerun.cwd.as_deref(), Some("/var/log"));

    Ok(())
}

#[test]
fn test_remote_history_store_evict_overflow_scoped() -> Result<()> {
    let scope_a = TargetScope::ssh("user@hostA").unwrap();
    let store_a = RemoteHistoryStore::in_memory(scope_a, 100)?;
    let scope_key_a = store_a.scope().as_storage_key();

    for i in 1..=5 {
        store_a.conn.execute(
            "INSERT INTO remote_history (scope, command_line, last_used_at) VALUES (?1, ?2, ?3)",
            params![&scope_key_a, format!("cmd {i}"), i],
        )?;
    }

    RemoteHistoryStore::evict_overflow(&store_a.conn, &scope_key_a, 3)?;
    let count: i64 = store_a.conn.query_row(
        "SELECT count(*) FROM remote_history WHERE scope = ?1",
        params![&scope_key_a],
        |r| r.get(0),
    )?;
    assert_eq!(count, 3);

    Ok(())
}

#[test]
fn test_remote_history_store_count_with_limit() -> Result<()> {
    let scope = TargetScope::ssh("alice@server-a").unwrap();
    let mut store = RemoteHistoryStore::in_memory(scope, 10)?;

    store.save(entry("cmd 1"))?;
    store.save(entry("cmd 2"))?;
    store.save(entry("cmd 3"))?;

    let base = query_all(RemoteHistoryDirection::Backward);
    assert_eq!(store.count(&base)?, 3);

    let zero_limit = RemoteHistoryQuery {
        limit: Some(0),
        ..base.clone()
    };
    assert_eq!(store.count(&zero_limit)?, 0);

    let clamped_limit = RemoteHistoryQuery {
        limit: Some(2),
        ..base.clone()
    };
    assert_eq!(store.count(&clamped_limit)?, 2);

    let large_limit = RemoteHistoryQuery {
        limit: Some(10),
        ..base.clone()
    };
    assert_eq!(store.count(&large_limit)?, 3);

    let negative_limit = RemoteHistoryQuery {
        limit: Some(-1),
        ..base
    };
    assert_eq!(store.count(&negative_limit)?, 0);

    Ok(())
}

#[test]
fn test_concurrent_remote_history_stores_save_without_busy_snapshot() -> crate::errors::Result<()> {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("concurrent_history.db3");
    let scope = TargetScope::ssh("user@host:22").unwrap();

    // Initialize schema first
    let _init = RemoteHistoryStore::open(&db_path, scope.clone(), 500)?;

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for worker in 0..2 {
        let path = db_path.clone();
        let scope_c = scope.clone();
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || -> crate::errors::Result<()> {
            let mut store = RemoteHistoryStore::open(&path, scope_c, 500)?;
            b.wait();
            for i in 0..100 {
                store.save(RemoteHistoryEntry {
                    id: None,
                    command_line: format!("cmd-{worker}-{i}"),
                    start_timestamp_ms: Some(1000 + i as i64),
                    session_id: Some(worker as i64),
                    hostname: None,
                    cwd: None,
                    duration_ms: Some(10),
                    exit_status: Some(0),
                    more_info: None,
                })?;
            }
            Ok(())
        }));
    }

    for h in handles {
        h.join().expect("worker thread panicked")?;
    }

    let verifier = RemoteHistoryStore::open(&db_path, scope, 500)?;
    assert_eq!(verifier.count(&query_all(RemoteHistoryDirection::Backward))?, 200);
    Ok(())
}

#[test]
fn test_search_non_positive_limit_returns_empty() -> Result<()> {
    let mut store = RemoteHistoryStore::in_memory(TargetScope::Local, 100)?;
    store.save(entry("echo hello"))?;

    for limit in [0, -1, -42] {
        let query = RemoteHistoryQuery {
            limit: Some(limit),
            ..query_all(RemoteHistoryDirection::Backward)
        };
        assert_eq!(store.count(&query)?, 0);
        assert!(store.search(&query)?.is_empty());
    }
    Ok(())
}
