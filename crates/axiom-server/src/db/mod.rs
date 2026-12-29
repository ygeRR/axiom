use anyhow::Context;
use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, TransactionBehavior};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::Semaphore;

const DEFAULT_MAX_POOL_CONNECTIONS: usize = 16;

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "001_core_identity",
        sql: include_str!("../../migrations/001_core_identity.sql"),
    },
    Migration {
        version: 2,
        name: "002_providers_and_channels",
        sql: include_str!("../../migrations/002_providers_and_channels.sql"),
    },
    Migration {
        version: 3,
        name: "003_accounts_and_crm",
        sql: include_str!("../../migrations/003_accounts_and_crm.sql"),
    },
    Migration {
        version: 4,
        name: "004_emails_attachments_actions",
        sql: include_str!("../../migrations/004_emails_attachments_actions.sql"),
    },
    Migration {
        version: 5,
        name: "005_rag_and_chat",
        sql: include_str!("../../migrations/005_rag_and_chat.sql"),
    },
    Migration {
        version: 6,
        name: "006_agy_cli_and_thinking_effort",
        sql: include_str!("../../migrations/006_agy_cli_and_thinking_effort.sql"),
    },
    Migration {
        version: 7,
        name: "007_personal_assistant",
        sql: include_str!("../../migrations/007_personal_assistant.sql"),
    },
    Migration {
        version: 8,
        name: "008_calendar_events",
        sql: include_str!("../../migrations/008_calendar_events.sql"),
    },
    Migration {
        version: 9,
        name: "009_projects_and_skills",
        sql: include_str!("../../migrations/009_projects_and_skills.sql"),
    },
    Migration {
        version: 10,
        name: "010_project_discovery_state",
        sql: include_str!("../../migrations/010_project_discovery_state.sql"),
    },
    Migration {
        version: 11,
        name: "011_user_cas_overlays",
        sql: include_str!("../../migrations/011_user_cas_overlays.sql"),
    },
];

struct PooledConnGuard {
    conn: Option<Connection>,
    idle: Arc<StdMutex<Vec<Connection>>>,
    max_idle: usize,
}

impl PooledConnGuard {
    fn as_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("pooled SQLite connection missing")
    }
}

impl Drop for PooledConnGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            // Never return a connection with an open transaction back to the pool.
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK;");
            }
            if conn.is_autocommit() {
                if let Ok(mut idle) = self.idle.lock() {
                    if idle.len() < self.max_idle {
                        idle.push(conn);
                    }
                }
            }
        }
    }
}

/// Bounded persistent SQLite connection pool (SYN-004).
/// Configures WAL mode once at startup and reuses open connections with warm page/statement caches.
#[derive(Clone, Debug)]
pub struct DbPool {
    db_path: Arc<PathBuf>,
    idle: Arc<StdMutex<Vec<Connection>>>,
    permits: Arc<Semaphore>,
    max_idle: usize,
}

impl DbPool {
    pub fn new(db_path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = db_path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create SQLite parent directory {}", parent.display())
                })?;
            }
        }
        let pool = Self {
            db_path: Arc::new(path),
            idle: Arc::new(StdMutex::new(Vec::with_capacity(DEFAULT_MAX_POOL_CONNECTIONS))),
            permits: Arc::new(Semaphore::new(DEFAULT_MAX_POOL_CONNECTIONS)),
            max_idle: DEFAULT_MAX_POOL_CONNECTIONS,
        };
        // Configure persistent WAL mode once during initialization before running migrations.
        {
            let bootstrap = Self::open_configured(pool.db_path.as_ref(), true)?;
            if let Ok(mut idle) = pool.idle.lock() {
                idle.push(bootstrap);
            }
        }
        pool.run_migrations()?;
        Ok(pool)
    }

    pub fn db_path(&self) -> &Path {
        self.db_path.as_ref()
    }

    fn open_configured(path: &Path, set_wal_mode: bool) -> anyhow::Result<Connection> {
        let conn = Connection::open(path).with_context(|| {
            format!("Failed to open SQLite database at {}", path.display())
        })?;
        conn.busy_timeout(Duration::from_millis(10_000))
            .context("Failed to set SQLite busy_timeout")?;
        if set_wal_mode {
            conn.pragma_update(None, "journal_mode", "WAL")
                .context("Failed to enable SQLite WAL journal_mode")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")
            .context("Failed to enable SQLite foreign_keys")?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .context("Failed to set SQLite synchronous = NORMAL")?;
        let _ = conn.pragma_update(None, "temp_store", "MEMORY");
        let _ = conn.pragma_update(None, "cache_size", -16_000i64);
        Ok(conn)
    }

    /// Opens a standalone configured SQLite connection (used by CLI maintenance & direct utilities).
    pub fn connect(&self) -> anyhow::Result<Connection> {
        Self::open_configured(self.db_path.as_ref(), false)
    }

    fn checkout(&self) -> anyhow::Result<PooledConnGuard> {
        let existing = self
            .idle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop();
        let conn = match existing {
            Some(c) => c,
            None => Self::open_configured(self.db_path.as_ref(), false)?,
        };
        Ok(PooledConnGuard {
            conn: Some(conn),
            idle: Arc::clone(&self.idle),
            max_idle: self.max_idle,
        })
    }

    pub fn run_migrations(&self) -> anyhow::Result<()> {
        let mut conn_guard = self.checkout()?;
        let conn = conn_guard.as_mut();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at TEXT NOT NULL
            );",
        )
        .context("Failed to ensure schema_migrations table")?;

        // SQLite requires PRAGMA foreign_keys = OFF outside an active transaction when a
        // migration rebuilds a referenced table (e.g. 006 rebuilding llm_providers while
        // email_accounts.llm_provider_id has ON DELETE SET NULL).
        conn.pragma_update(None, "foreign_keys", "OFF")
            .context("Failed to temporarily disable SQLite foreign_keys for migrations")?;

        let mig_res = (|| -> anyhow::Result<()> {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("Failed to begin IMMEDIATE migration transaction")?;

            let mut applied = HashSet::new();
            {
                let mut stmt = tx.prepare("SELECT version FROM schema_migrations")?;
                let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
                for r in rows {
                    applied.insert(r?);
                }
            }

            let mut any_applied = false;
            for m in MIGRATIONS {
                if applied.contains(&m.version) {
                    continue;
                }
                tx.execute_batch(m.sql)
                    .with_context(|| format!("Migration {} ({}) failed", m.version, m.name))?;
                tx.execute(
                    "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3)",
                    params![m.version, m.name, now_iso()],
                )
                .with_context(|| {
                    format!("Failed recording migration {} ({})", m.version, m.name)
                })?;
                any_applied = true;
            }

            if any_applied {
                let mut fk_stmt = tx
                    .prepare("PRAGMA foreign_key_check")
                    .context("Failed to prepare PRAGMA foreign_key_check")?;
                let fk_violation = fk_stmt.exists([])?;
                drop(fk_stmt);
                if fk_violation {
                    anyhow::bail!("SQLite foreign_key_check failed after running migrations");
                }
            }

            tx.commit().context("Failed committing SQLite migrations")?;
            Ok(())
        })();

        let restore_fk = conn
            .pragma_update(None, "foreign_keys", "ON")
            .context("Failed to restore SQLite foreign_keys = ON after migrations");

        mig_res?;
        restore_fk?;

        Ok(())
    }

    pub async fn call<F, T>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .context("SQLite connection pool closed")?;
        let pool = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut conn_guard = pool.checkout()?;
            f(conn_guard.as_mut())
        })
        .await
        .context("SQLite blocking task panicked")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pool_reuses_connections_and_rolls_back_aborted_transactions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("pool_test.db");
        let pool = DbPool::new(&db_path).expect("DbPool::new");

        // Verify migration 011 created `user_cas_overlays`
        let has_overlays: bool = pool
            .call(|conn| {
                let exists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='user_cas_overlays'",
                    [],
                    |r| r.get(0),
                )?;
                Ok(exists == 1)
            })
            .await
            .expect("query sqlite_master");
        assert!(has_overlays);

        // Start an uncommitted transaction and return Err; PooledConnGuard must roll it back
        // so the returned connection can be reused cleanly on the next call.
        let err_res: anyhow::Result<()> = pool
            .call(|conn| {
                conn.execute_batch("BEGIN IMMEDIATE")?;
                conn.execute(
                    "INSERT INTO users (id, username, display_name, role, password_hash, created_at, updated_at)
                     VALUES ('pool_rollback_u', 'pool_rollback_u', 'Rollback Test', 'member', 'hash', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    [],
                )?;
                anyhow::bail!("simulated failure mid-transaction")
            })
            .await;
        assert!(err_res.is_err());

        // Subsequent call must succeed in autocommit mode and not see the rolled-back row.
        let (is_autocommit, row_count): (bool, i64) = pool
            .call(|conn| {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM users WHERE id = 'pool_rollback_u'",
                    [],
                    |r| r.get(0),
                )?;
                Ok((conn.is_autocommit(), count))
            })
            .await
            .expect("subsequent call after rollback");
        assert!(is_autocommit);
        assert_eq!(row_count, 0);
    }
}
