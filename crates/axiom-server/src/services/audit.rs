use crate::db::{now_iso, DbPool};
use crate::error::AppError;
use crate::services::email::owa_cdp::find_browser_binary;
use crate::services::email::OwaSessionRegistry;
use axiom_shared::{
    AccountType, AuditLogEntry, AuditLogsQuery, AuditLogsResponse, ConnectorHealthDto,
    OwaEnvironmentHealthDto, OwaProfileHealthDto, StorageIntegrityReport,
};
use rusqlite::{params, types::Value as SqlValue};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;
use uuid::Uuid;
use walkdir::WalkDir;

#[derive(Clone)]
pub struct AuditService {
    db: DbPool,
}

impl AuditService {
    pub fn new(db: DbPool) -> Self {
        Self { db }
    }

    pub async fn record(
        &self,
        user_id: Option<&str>,
        action: &str,
        entity_type: &str,
        entity_id: Option<&str>,
        details: Value,
    ) {
        let id = Uuid::new_v4().to_string();
        let uid = user_id.map(str::to_string);
        let action_s = action.to_string();
        let entity_type_s = entity_type.to_string();
        let entity_id_s = entity_id.map(str::to_string);
        let details_str = serde_json::to_string(&details).unwrap_or_else(|_| "{}".to_string());
        let created_at = now_iso();

        tracing::info!(
            user_id = ?uid,
            action = %action_s,
            entity_type = %entity_type_s,
            entity_id = ?entity_id_s,
            "audit_event"
        );

        let res = self
            .db
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO audit_logs (id, user_id, action, entity_type, entity_id, details_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![id, uid, action_s, entity_type_s, entity_id_s, details_str, created_at],
                )?;
                Ok(())
            })
            .await;

        if let Err(e) = res {
            tracing::warn!(error = %e, "Failed writing audit_logs row");
        }
    }

    pub async fn query_logs(&self, q: AuditLogsQuery) -> Result<AuditLogsResponse, AppError> {
        let limit = q.limit.unwrap_or(100).clamp(1, 500);
        let offset = q.offset.unwrap_or(0);
        let action_filter = q
            .action
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let entity_filter = q
            .entity_type
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let (logs, total) = self
            .db
            .call(move |conn| {
                let mut where_clauses = vec!["1=1".to_string()];
                let mut bind_params: Vec<SqlValue> = Vec::new();

                if let Some(ref act) = action_filter {
                    where_clauses.push(format!("a.action = ?{}", bind_params.len() + 1));
                    bind_params.push(SqlValue::Text(act.clone()));
                }
                if let Some(ref ent) = entity_filter {
                    where_clauses.push(format!("a.entity_type = ?{}", bind_params.len() + 1));
                    bind_params.push(SqlValue::Text(ent.clone()));
                }

                let where_sql = where_clauses.join(" AND ");
                let count_sql = format!("SELECT COUNT(*) FROM audit_logs a WHERE {where_sql}");
                let total: i64 = conn.query_row(
                    &count_sql,
                    rusqlite::params_from_iter(bind_params.iter()),
                    |r| r.get(0),
                )?;

                let limit_idx = bind_params.len() + 1;
                let offset_idx = bind_params.len() + 2;
                let data_sql = format!(
                    "SELECT a.id, a.user_id, u.username, a.action, a.entity_type, a.entity_id, a.details_json, a.created_at
                     FROM audit_logs a
                     LEFT JOIN users u ON u.id = a.user_id
                     WHERE {where_sql}
                     ORDER BY a.created_at DESC
                     LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
                );
                bind_params.push(SqlValue::Integer(limit as i64));
                bind_params.push(SqlValue::Integer(offset as i64));

                let mut stmt = conn.prepare(&data_sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(bind_params.iter()), |r| {
                    let details_raw: String = r.get(6)?;
                    let details = serde_json::from_str(&details_raw).unwrap_or(Value::Object(Default::default()));
                    Ok(AuditLogEntry {
                        id: r.get(0)?,
                        user_id: r.get(1)?,
                        username: r.get(2)?,
                        action: r.get(3)?,
                        entity_type: r.get(4)?,
                        entity_id: r.get(5)?,
                        details,
                        created_at: r.get(7)?,
                    })
                })?;

                let mut items = Vec::new();
                for row in rows {
                    items.push(row?);
                }
                Ok((items, total))
            })
            .await?;

        Ok(AuditLogsResponse {
            logs,
            total,
            limit,
            offset,
        })
    }

    pub async fn storage_integrity(&self, data_dir: &Path) -> Result<StorageIntegrityReport, AppError> {
        self.storage_integrity_with_owa(data_dir, None).await
    }

    pub async fn storage_integrity_with_owa(
        &self,
        data_dir: &Path,
        owa_sessions: Option<&OwaSessionRegistry>,
    ) -> Result<StorageIntegrityReport, AppError> {
        let storage_root = data_dir.join("storage");
        let storage_root_owned = storage_root.clone();
        let profiles_root_owned = data_dir.join("browser-profiles");
        let data_dir_owned = data_dir.to_path_buf();

        let active_owa_ids: HashSet<String> = match owa_sessions {
            Some(reg) => reg.active_account_ids().await,
            None => HashSet::new(),
        };

        #[allow(clippy::type_complexity)]
        let (db_integrity_ok, total_cas_blobs, unreferenced_cas_blobs, blobs, connectors): (
            bool,
            i64,
            i64,
            Vec<(String, String, i64)>,
            Vec<ConnectorHealthDto>,
        ) = self
            .db
            .call(|conn| {
                let check_res: String = conn
                    .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
                    .unwrap_or_else(|_| "error".to_string());
                let db_ok = check_res.eq_ignore_ascii_case("ok");

                let mut stmt = conn.prepare("SELECT sha256, storage_key, byte_size FROM cas_blobs")?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?;
                let mut list = Vec::new();
                for row in rows {
                    list.push(row?);
                }
                let count = list.len() as i64;

                let unreferenced: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM cas_blobs cb
                         WHERE NOT EXISTS (SELECT 1 FROM email_attachments ea WHERE ea.sha256 = cb.sha256)",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);

                let mut c_stmt = conn.prepare(
                    "SELECT id, email_address, display_name, provider_type, is_enabled, last_sync_at, last_error
                     FROM email_accounts ORDER BY created_at ASC",
                )?;
                let c_rows = c_stmt.query_map([], |r| {
                    let ptype_str: String = r.get(3)?;
                    let provider_type = AccountType::from_str(&ptype_str).unwrap_or(AccountType::Imap);
                    Ok(ConnectorHealthDto {
                        id: r.get(0)?,
                        email_address: r.get(1)?,
                        display_name: r.get(2)?,
                        provider_type,
                        is_enabled: r.get::<_, i64>(4)? != 0,
                        last_sync_at: r.get(5)?,
                        last_error: r.get(6)?,
                    })
                })?;
                let mut connectors = Vec::new();
                for row in c_rows {
                    connectors.push(row?);
                }

                Ok((db_ok, count, unreferenced, list, connectors))
            })
            .await?;

        let connectors_for_owa = connectors.clone();
        let integrity = tokio::task::spawn_blocking(move || {
            let cas_root_exists = storage_root_owned.is_dir();
            let cas_root_writable = if cas_root_exists {
                let probe = storage_root_owned.join(format!(".probe_{}.tmp", std::process::id()));
                match std::fs::write(&probe, b"ok") {
                    Ok(_) => {
                        let _ = std::fs::remove_file(&probe);
                        true
                    }
                    Err(_) => false,
                }
            } else {
                false
            };

            let mut known_keys = HashSet::new();
            let mut missing_blob_files: i64 = 0;
            let mut corrupt_blob_files: i64 = 0;
            for (sha, key, expected_size) in &blobs {
                known_keys.insert(key.clone());
                let key_path = std::path::Path::new(key);
                let safe_rel = !key.is_empty()
                    && !key_path.is_absolute()
                    && key_path
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)));
                if !safe_rel {
                    corrupt_blob_files += 1;
                    continue;
                }
                let p = storage_root_owned.join(key_path);
                if !p.starts_with(&storage_root_owned) {
                    corrupt_blob_files += 1;
                    continue;
                }
                if !p.is_file() {
                    missing_blob_files += 1;
                    continue;
                }
                let size_ok = std::fs::metadata(&p)
                    .map(|m| m.len() as i64 == *expected_size)
                    .unwrap_or(false);
                if !size_ok {
                    corrupt_blob_files += 1;
                    continue;
                }
                if !verify_file_sha256(&p, sha) {
                    corrupt_blob_files += 1;
                }
            }

            let mut orphan_disk_files: i64 = 0;
            let mut orphan_examples = Vec::new();
            if cas_root_exists {
                for entry in WalkDir::new(&storage_root_owned).into_iter().flatten() {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let fname = entry.file_name().to_string_lossy();
                    if fname.ends_with(".tmp") || fname.starts_with('.') {
                        continue;
                    }
                    if let Ok(rel) = entry.path().strip_prefix(&storage_root_owned) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        if !known_keys.contains(&rel_str) {
                            orphan_disk_files += 1;
                            if orphan_examples.len() < 20 {
                                orphan_examples.push(rel_str);
                            }
                        }
                    }
                }
            }

            // OWA CDP environment & profile diagnostics
            let browser_bin = find_browser_binary(None);
            let profiles_root_exists = profiles_root_owned.is_dir();
            let probe_dir = if profiles_root_exists {
                &profiles_root_owned
            } else {
                &data_dir_owned
            };
            let profiles_root_writable = if probe_dir.is_dir() {
                let probe = probe_dir.join(format!(".owa_probe_{}.tmp", std::process::id()));
                match std::fs::write(&probe, b"ok") {
                    Ok(_) => {
                        let _ = std::fs::remove_file(&probe);
                        true
                    }
                    Err(_) => false,
                }
            } else {
                false
            };

            let mut owa_profiles = Vec::new();
            for c in &connectors_for_owa {
                if c.provider_type == AccountType::OwaCdp {
                    let pdir = profiles_root_owned.join(&c.id);
                    let profile_exists = pdir.is_dir();
                    let has_devtools_port = pdir.join("DevToolsActivePort").is_file();
                    owa_profiles.push(OwaProfileHealthDto {
                        account_id: c.id.clone(),
                        email_address: c.email_address.clone(),
                        profile_exists,
                        has_devtools_port,
                        active_session: active_owa_ids.contains(&c.id),
                        last_error: c.last_error.clone(),
                    });
                }
            }

            let owa_health = OwaEnvironmentHealthDto {
                browser_detected: browser_bin.is_some(),
                browser_path: browser_bin.map(|p| p.display().to_string()),
                profiles_root_exists,
                profiles_root_writable,
                owa_accounts_count: owa_profiles.len(),
                profiles: owa_profiles,
            };

            (
                cas_root_exists,
                cas_root_writable,
                missing_blob_files,
                corrupt_blob_files,
                orphan_disk_files,
                orphan_examples,
                owa_health,
            )
        })
        .await
        .map_err(|e| AppError::Internal(format!("Storage check task failed: {e}")))?;

        let status = if db_integrity_ok && integrity.2 == 0 && integrity.3 == 0 {
            "ok".to_string()
        } else {
            "degraded".to_string()
        };

        Ok(StorageIntegrityReport {
            status,
            db_integrity_ok,
            cas_root_exists: integrity.0,
            cas_root_writable: integrity.1,
            total_cas_blobs,
            missing_blob_files: integrity.2,
            corrupt_blob_files: integrity.3,
            unreferenced_cas_blobs,
            orphan_disk_files: integrity.4,
            orphan_examples: integrity.5,
            connectors,
            owa_health: Some(integrity.6),
            checked_at: now_iso(),
        })
    }
}

fn verify_file_sha256(path: &Path, expected_hex: &str) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    let actual = hex::encode(hasher.finalize());
    actual.eq_ignore_ascii_case(expected_hex.trim())
}
