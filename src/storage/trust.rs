use chrono::Utc;
use color_eyre::eyre::eyre;
use rusqlite::{OptionalExtension, Row};
use tracing::instrument;

use super::SqliteStorage;
use crate::{
    errors::Result,
    model::{TrustedCompletion, WorkspaceTrustKind, WorkspaceTrustKindTag, WorkspaceTrustRecord},
};

impl SqliteStorage {
    /// Retrieves a `workspace_trust` record by its exact canonical path.
    #[instrument(skip_all)]
    pub async fn get_workspace_trust(&self, path: &str) -> Result<Option<WorkspaceTrustRecord>> {
        let path = path.to_string();
        self.client
            .conn(move |conn| {
                let query = r#"
                    SELECT path, kind, completions_hash, completions_json, updated_at
                    FROM workspace_trust
                    WHERE path = ?1
                "#;
                tracing::trace!("Querying workspace trust for {path}:\n{query}");
                Ok(conn
                    .query_row(query, [&path], |row| WorkspaceTrustRecord::try_from(row))
                    .optional()?)
            })
            .await
    }

    /// Lists all `workspace_trust` records ordered by path.
    #[instrument(skip_all)]
    pub async fn list_workspace_trust(&self) -> Result<Vec<WorkspaceTrustRecord>> {
        self.client
            .conn(|conn| {
                let query = r#"
                    SELECT path, kind, completions_hash, completions_json, updated_at
                    FROM workspace_trust
                    ORDER BY path ASC
                "#;
                tracing::trace!("Listing workspace trust records:\n{query}");
                let mut stmt = conn.prepare(query)?;
                let rows = stmt
                    .query_map([], |row| WorkspaceTrustRecord::try_from(row))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Upserts a `folder_allow` or `folder_deny` record for a canonical workspace directory path.
    #[instrument(skip_all)]
    pub async fn upsert_workspace_folder_trust(&self, workspace_path: &str, allow: bool) -> Result<()> {
        let workspace_path = workspace_path.to_string();
        let kind = if allow {
            WorkspaceTrustKind::FolderAllow
        } else {
            WorkspaceTrustKind::FolderDeny
        };
        let now = Utc::now();

        self.client
            .conn_mut(move |conn| {
                let query = r#"
                    INSERT INTO workspace_trust (path, kind, completions_hash, completions_json, updated_at)
                    VALUES (?1, ?2, NULL, NULL, ?3)
                    ON CONFLICT(path) DO UPDATE SET
                        kind = excluded.kind,
                        completions_hash = NULL,
                        completions_json = NULL,
                        updated_at = excluded.updated_at
                "#;
                tracing::trace!("Upserting folder trust for {workspace_path}:\n{query}");
                conn.execute(query, (&workspace_path, kind.as_ref(), &now))?;
                Ok(())
            })
            .await
    }

    /// Upserts a `file_content` record for a canonical workspace directory path.
    #[instrument(skip_all)]
    pub async fn upsert_workspace_file_trust(
        &self,
        workspace_path: &str,
        completions_hash: &str,
        completions_json: &str,
    ) -> Result<()> {
        let workspace_path = workspace_path.to_string();
        let completions_hash = completions_hash.to_string();
        let completions_json = completions_json.to_string();
        let now = Utc::now();

        self.client
            .conn_mut(move |conn| {
                let query = r#"
                    INSERT INTO workspace_trust (path, kind, completions_hash, completions_json, updated_at)
                    VALUES (?1, ?2, ?3, ?4, ?5)
                    ON CONFLICT(path) DO UPDATE SET
                        kind = excluded.kind,
                        completions_hash = excluded.completions_hash,
                        completions_json = excluded.completions_json,
                        updated_at = excluded.updated_at
                "#;
                tracing::trace!("Upserting file trust for {workspace_path}:\n{query}");
                conn.execute(
                    query,
                    (
                        &workspace_path,
                        WorkspaceTrustKindTag::FileContent.as_ref(),
                        &completions_hash,
                        &completions_json,
                        &now,
                    ),
                )?;
                Ok(())
            })
            .await
    }

    /// Deletes any `workspace_trust` record matching the given canonical workspace path.
    #[instrument(skip_all)]
    pub async fn delete_workspace_trust(&self, path: &str) -> Result<usize> {
        let path = path.to_string();
        self.client
            .conn_mut(move |conn| {
                let query = "DELETE FROM workspace_trust WHERE path = ?1";
                tracing::trace!("Deleting workspace trust record for {path}:\n{query}");
                let deleted = conn.execute(query, [&path])?;
                Ok(deleted)
            })
            .await
    }

    /// Deletes all records from `workspace_trust`.
    #[instrument(skip_all)]
    pub async fn delete_all_workspace_trust(&self) -> Result<usize> {
        self.client
            .conn_mut(|conn| {
                let query = "DELETE FROM workspace_trust";
                tracing::trace!("Deleting all workspace trust records:\n{query}");
                let deleted = conn.execute(query, [])?;
                Ok(deleted)
            })
            .await
    }
}

impl<'a> TryFrom<&'a Row<'a>> for WorkspaceTrustRecord {
    type Error = rusqlite::Error;

    fn try_from(row: &'a Row<'a>) -> std::result::Result<Self, Self::Error> {
        let path: String = row.get(0)?;
        let kind_str: String = row.get(1)?;
        let kind_tag: WorkspaceTrustKindTag = kind_str.parse().map_err(|_| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                eyre!("Unknown workspace trust kind: {kind_str}").into(),
            )
        })?;
        let completions_hash: Option<String> = row.get(2)?;
        let completions_json: Option<String> = row.get(3)?;
        let kind = match (kind_tag, completions_hash, completions_json) {
            (WorkspaceTrustKindTag::FolderAllow, None, None) => WorkspaceTrustKind::FolderAllow,
            (WorkspaceTrustKindTag::FolderDeny, None, None) => WorkspaceTrustKind::FolderDeny,
            (WorkspaceTrustKindTag::FileContent, Some(completions_hash), Some(json)) => {
                let completions: Vec<TrustedCompletion> = serde_json::from_str(&json).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
                })?;
                WorkspaceTrustKind::FileContent {
                    completions_hash,
                    completions,
                }
            }
            (WorkspaceTrustKindTag::FileContent, _, _) => {
                return Err(rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Null,
                    eyre!("Missing completions_hash or completions_json for file_content trust record").into(),
                ));
            }
            (WorkspaceTrustKindTag::FolderAllow | WorkspaceTrustKindTag::FolderDeny, _, _) => {
                return Err(rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    eyre!("Unexpected completions_hash/json for folder trust record").into(),
                ));
            }
        };
        let updated_at = row.get(4)?;

        Ok(Self { path, kind, updated_at })
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[tokio::test]
    async fn test_workspace_trust_crud_and_conflict_cleanup() {
        let storage = SqliteStorage::new_in_memory().await.unwrap();

        let workspace = "/tmp/repo";
        let completions = vec![TrustedCompletion {
            root_cmd: Some("git".to_string()),
            variable: "branch".to_string(),
            provider: "git branch".to_string(),
        }];
        let json = serde_json::to_string(&completions).unwrap();

        // Save folder_deny first
        storage.upsert_workspace_folder_trust(workspace, false).await.unwrap();
        let rec = storage.get_workspace_trust(workspace).await.unwrap().unwrap();
        assert_eq!(rec.kind, WorkspaceTrustKind::FolderDeny);

        // Save file_content -> replaces folder_deny on the same workspace key
        storage
            .upsert_workspace_file_trust(workspace, "abc123", &json)
            .await
            .unwrap();
        let file_rec = storage.get_workspace_trust(workspace).await.unwrap().unwrap();
        assert_eq!(
            file_rec.kind,
            WorkspaceTrustKind::FileContent {
                completions_hash: "abc123".to_string(),
                completions,
            }
        );

        // Save folder_allow -> replaces file_content on the same workspace key
        storage.upsert_workspace_folder_trust(workspace, true).await.unwrap();
        let dir_rec = storage.get_workspace_trust(workspace).await.unwrap().unwrap();
        assert_eq!(dir_rec.kind, WorkspaceTrustKind::FolderAllow);

        // List & delete
        let list = storage.list_workspace_trust().await.unwrap();
        assert_eq!(list.len(), 1);
        let deleted = storage.delete_workspace_trust(workspace).await.unwrap();
        assert_eq!(deleted, 1);
        assert!(storage.list_workspace_trust().await.unwrap().is_empty());

        // Delete all
        storage.upsert_workspace_folder_trust(workspace, true).await.unwrap();
        storage
            .upsert_workspace_folder_trust("/tmp/repo2", false)
            .await
            .unwrap();
        assert_eq!(storage.delete_all_workspace_trust().await.unwrap(), 2);
        assert!(storage.list_workspace_trust().await.unwrap().is_empty());
    }
}
