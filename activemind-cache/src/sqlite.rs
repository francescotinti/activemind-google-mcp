//! SQLite adapter for `EntityCache` (a single file): `INSERT OR REPLACE`,
//! `delete_missing` with `NOT IN`, `lower(name)` in the matches by name.
//! Cross-process concurrency: `journal_mode=WAL` + `busy_timeout=5000`,
//! idempotent upserts.
//!
//! Reads use a READ-ONLY connection (missing file → `NotAvailable`, never
//! created: a pure reader must not create the cache); writes and `ensure` use
//! a read-write connection that creates directory, file, WAL and schema.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use activemind_utils::cache::{CacheError, CacheOp, EntityCache, EntityRow};

/// Label of the cache in error messages.
pub const DB: &str = "entities.sqlite";

/// DDL of the cache: tables, columns and indexes.
pub const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS entities (
        customer_id TEXT NOT NULL,
        entity_type TEXT NOT NULL,
        entity_id TEXT NOT NULL,
        name TEXT NOT NULL,
        parent_id TEXT,
        subtype TEXT,
        status TEXT,
        updated_at REAL NOT NULL,
        PRIMARY KEY (customer_id, entity_type, entity_id)
    );
    CREATE INDEX IF NOT EXISTS idx_entities_name
        ON entities(customer_id, entity_type, name);
    CREATE INDEX IF NOT EXISTS idx_entities_parent
        ON entities(customer_id, entity_type, parent_id);
";

const COLS: &str = "entity_id, name, parent_id, subtype, status";

pub struct SqliteEntityCache {
    path: PathBuf,
}

fn open_err(e: rusqlite::Error) -> CacheError {
    CacheError::backend(DB, CacheOp::Open, e)
}
fn read_err(e: rusqlite::Error) -> CacheError {
    CacheError::backend(DB, CacheOp::Read, e)
}
fn query_err(e: rusqlite::Error) -> CacheError {
    CacheError::backend(DB, CacheOp::Query, e)
}
fn write_err(e: rusqlite::Error) -> CacheError {
    CacheError::backend(DB, CacheOp::Write, e)
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EntityRow> {
    Ok(EntityRow {
        entity_id: r.get(0)?,
        name: r.get(1)?,
        parent_id: r.get(2)?,
        subtype: r.get(3)?,
        status: r.get(4)?,
    })
}

impl SqliteEntityCache {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn open_ro(&self) -> Result<Connection, CacheError> {
        if !self.path.is_file() {
            return Err(CacheError::NotAvailable { store: DB });
        }
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(open_err)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(open_err)?;
        Ok(conn)
    }

    /// Opens read-write: directory, WAL, 5 s busy timeout, DDL.
    fn open_rw(&self) -> Result<Connection, CacheError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&self.path).map_err(open_err)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(open_err)?;
        // The PRAGMA returns one row with the effective journal mode.
        let _ = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0));
        conn.execute_batch(SCHEMA)
            .map_err(|e| CacheError::backend(DB, CacheOp::Migrate, e))?;
        Ok(conn)
    }
}

impl EntityCache for SqliteEntityCache {
    fn available(&self) -> bool {
        self.path.is_file()
    }

    fn ensure(&self) -> Result<(), CacheError> {
        self.open_rw().map(drop)
    }

    fn get(
        &self,
        customer_id: &str,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<Option<EntityRow>, CacheError> {
        let conn = self.open_ro()?;
        conn.query_row(
            &format!(
                "SELECT {COLS} FROM entities \
                 WHERE customer_id = ?1 AND entity_type = ?2 AND entity_id = ?3"
            ),
            rusqlite::params![customer_id, entity_type, entity_id],
            row,
        )
        .optional()
        .map_err(read_err)
    }

    fn find_by_name(
        &self,
        customer_id: &str,
        entity_type: &str,
        needle: &str,
        fuzzy: bool,
    ) -> Result<Vec<EntityRow>, CacheError> {
        let conn = self.open_ro()?;
        // `lower(name)` is ASCII-only in SQLite and the LIKE does not escape
        // metacharacters (known quirk, kept for output compatibility). The order
        // is made total with `rowid` (= scan of the `idx_entities_name` index →
        // insertion order on ties).
        let (sql, pattern) = if fuzzy {
            (
                format!(
                    "SELECT {COLS} FROM entities \
                     WHERE customer_id = ?1 AND entity_type = ?2 AND lower(name) LIKE ?3 \
                     ORDER BY rowid"
                ),
                format!("%{needle}%"),
            )
        } else {
            (
                format!(
                    "SELECT {COLS} FROM entities \
                     WHERE customer_id = ?1 AND entity_type = ?2 AND lower(name) = ?3 \
                     ORDER BY rowid"
                ),
                needle.to_string(),
            )
        };
        let mut stmt = conn.prepare(&sql).map_err(query_err)?;
        let it = stmt
            .query_map(rusqlite::params![customer_id, entity_type, pattern], row)
            .map_err(query_err)?;
        let mut out = Vec::new();
        for r in it {
            out.push(r.map_err(read_err)?);
        }
        Ok(out)
    }

    fn upsert_batch(
        &self,
        customer_id: &str,
        entity_type: &str,
        entries: &[EntityRow],
        now: f64,
    ) -> Result<usize, CacheError> {
        if entries.is_empty() {
            return Ok(0);
        }
        let conn = self.open_rw()?;
        let tx = conn.unchecked_transaction().map_err(write_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR REPLACE INTO entities \
                     (customer_id, entity_type, entity_id, name, parent_id, \
                     subtype, status, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .map_err(query_err)?;
            for e in entries {
                stmt.execute(rusqlite::params![
                    customer_id,
                    entity_type,
                    e.entity_id,
                    e.name,
                    e.parent_id,
                    e.subtype,
                    e.status,
                    now
                ])
                .map_err(write_err)?;
            }
        }
        tx.commit().map_err(write_err)?;
        Ok(entries.len())
    }

    fn delete_missing(
        &self,
        customer_id: &str,
        entity_type: &str,
        keep_ids: &[String],
    ) -> Result<usize, CacheError> {
        let conn = self.open_rw()?;
        if keep_ids.is_empty() {
            return conn
                .execute(
                    "DELETE FROM entities WHERE customer_id = ?1 AND entity_type = ?2",
                    rusqlite::params![customer_id, entity_type],
                )
                .map_err(write_err);
        }
        let placeholders = vec!["?"; keep_ids.len()].join(",");
        let sql = format!(
            "DELETE FROM entities WHERE customer_id = ? AND entity_type = ? \
             AND entity_id NOT IN ({placeholders})"
        );
        let args: Vec<&str> = [customer_id, entity_type]
            .into_iter()
            .chain(keep_ids.iter().map(String::as_str))
            .collect();
        conn.execute(&sql, rusqlite::params_from_iter(args))
            .map_err(write_err)
    }

    fn oldest_update(
        &self,
        customer_id: &str,
        entity_type: &str,
    ) -> Result<Option<f64>, CacheError> {
        let conn = self.open_ro()?;
        conn.query_row(
            "SELECT MIN(updated_at) FROM entities \
             WHERE customer_id = ?1 AND entity_type = ?2",
            rusqlite::params![customer_id, entity_type],
            |r| r.get::<_, Option<f64>>(0),
        )
        .map_err(read_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_on_sqlite() {
        activemind_utils::cache::contract::entity_cache_contract(&|| {
            let dir = tempfile::tempdir().unwrap();
            let store = SqliteEntityCache::new(dir.path().join("entities.sqlite"));
            Box::new(Holder { _dir: dir, store })
        });
    }

    #[test]
    fn ensure_enables_wal() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteEntityCache::new(dir.path().join("entities.sqlite"));
        store.ensure().unwrap();
        let conn = Connection::open(store.path()).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    struct Holder {
        _dir: tempfile::TempDir,
        store: SqliteEntityCache,
    }

    impl EntityCache for Holder {
        fn available(&self) -> bool {
            self.store.available()
        }
        fn ensure(&self) -> Result<(), CacheError> {
            self.store.ensure()
        }
        fn get(&self, c: &str, t: &str, i: &str) -> Result<Option<EntityRow>, CacheError> {
            self.store.get(c, t, i)
        }
        fn find_by_name(
            &self,
            c: &str,
            t: &str,
            n: &str,
            f: bool,
        ) -> Result<Vec<EntityRow>, CacheError> {
            self.store.find_by_name(c, t, n, f)
        }
        fn upsert_batch(
            &self,
            c: &str,
            t: &str,
            e: &[EntityRow],
            now: f64,
        ) -> Result<usize, CacheError> {
            self.store.upsert_batch(c, t, e, now)
        }
        fn delete_missing(&self, c: &str, t: &str, k: &[String]) -> Result<usize, CacheError> {
            self.store.delete_missing(c, t, k)
        }
        fn oldest_update(&self, c: &str, t: &str) -> Result<Option<f64>, CacheError> {
            self.store.oldest_update(c, t)
        }
    }
}
