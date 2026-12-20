//! PostgreSQL adapter for `EntityCache`. The SQL lives here once; the user
//! chooses two things:
//!
//! - **who opens the transaction** ([`PgExecutor`]): by default a connection
//!   of its own ([`OwnConnection`]); an application with a pool, several
//!   tenants or row-level security passes its own executor;
//! - **where the rows live** ([`PgLayout`]): name of the table and of the
//!   scope column. Extra columns with a default value (for example the
//!   tenant's) are harmless: the adapter never names them.
//!
//! Same rules as the SQLite adapter, with one declared difference:
//! `lower(name)` here follows the database's rules (in SQLite it is ASCII only).
//!
//! The driver is synchronous: a call from inside an async runtime must be
//! moved to a blocking thread. [`PgEntityCache::connect`] opens without TLS;
//! for an encrypted connection or a different schema build the
//! `postgres::Client` separately and use [`PgEntityCache::from_client`].

use std::sync::{Mutex, PoisonError};

use activemind_utils::cache::{CacheError, CacheOp, EntityCache, EntityRow};
use postgres::{Client, NoTls, Row, Transaction};

/// Label of the cache in error messages.
pub const DB: &str = "entities (postgres)";

/// Table and scope column. They are names written in the code of the adapter's
/// user, never data received from outside: they go into the SQL as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PgLayout {
    pub table: &'static str,
    pub scope_column: &'static str,
}

impl Default for PgLayout {
    fn default() -> Self {
        Self {
            table: "entities",
            scope_column: "scope",
        }
    }
}

impl PgLayout {
    /// The minimal table the adapter can use. `seq` keeps the write order: for
    /// equal names the rows come out in the order they were written, as in
    /// SQLite.
    pub fn schema_sql(&self) -> String {
        let (t, s) = (self.table, self.scope_column);
        format!(
            "CREATE TABLE IF NOT EXISTS {t} (
                {s} TEXT NOT NULL,
                entity_type TEXT NOT NULL,
                entity_id TEXT NOT NULL,
                name TEXT NOT NULL,
                parent_id TEXT,
                subtype TEXT,
                status TEXT,
                updated_at DOUBLE PRECISION NOT NULL,
                seq BIGSERIAL,
                PRIMARY KEY ({s}, entity_type, entity_id)
            );
            CREATE INDEX IF NOT EXISTS idx_{t}_name ON {t}({s}, entity_type, lower(name));
            CREATE INDEX IF NOT EXISTS idx_{t}_parent ON {t}({s}, entity_type, parent_id);"
        )
    }
}

/// Gives the adapter a transaction and prepares the table.
pub trait PgExecutor: Send + Sync {
    /// Runs `f` in ONE transaction: commits on success, rolls back otherwise.
    fn transaction<T>(
        &self,
        op: CacheOp,
        f: impl FnOnce(&mut Transaction<'_>) -> Result<T, postgres::Error>,
    ) -> Result<T, CacheError>;

    /// Makes the table usable. `ddl` is [`PgLayout::schema_sql`]: an executor
    /// that creates tables with its own migrations ignores it and only verifies.
    fn prepare(&self, ddl: &str) -> Result<(), CacheError>;
}

fn err(op: CacheOp) -> impl Fn(postgres::Error) -> CacheError {
    move |e| CacheError::backend(DB, op, e)
}

/// The default executor: a single connection, table created on demand.
pub struct OwnConnection {
    client: Mutex<Client>,
}

impl PgExecutor for OwnConnection {
    fn transaction<T>(
        &self,
        op: CacheOp,
        f: impl FnOnce(&mut Transaction<'_>) -> Result<T, postgres::Error>,
    ) -> Result<T, CacheError> {
        let mut client = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        let mut tx = client.transaction().map_err(err(op))?;
        let out = f(&mut tx).map_err(err(op))?;
        tx.commit().map_err(err(op))?;
        Ok(out)
    }

    fn prepare(&self, ddl: &str) -> Result<(), CacheError> {
        self.client
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .batch_execute(ddl)
            .map_err(err(CacheOp::Migrate))
    }
}

pub struct PgEntityCache<X: PgExecutor = OwnConnection> {
    exec: X,
    layout: PgLayout,
}

fn row(r: &Row) -> EntityRow {
    EntityRow {
        entity_id: r.get(0),
        name: r.get(1),
        parent_id: r.get(2),
        subtype: r.get(3),
        status: r.get(4),
    }
}

const COLS: &str = "entity_id, name, parent_id, subtype, status";

impl PgEntityCache {
    /// Opens a connection without TLS to the given address.
    pub fn connect(url: &str) -> Result<Self, CacheError> {
        Client::connect(url, NoTls)
            .map(Self::from_client)
            .map_err(err(CacheOp::Open))
    }

    /// Uses an already open connection (TLS, schema, role chosen by the caller).
    pub fn from_client(client: Client) -> Self {
        Self::with_executor(
            OwnConnection {
                client: Mutex::new(client),
            },
            PgLayout::default(),
        )
    }
}

impl<X: PgExecutor> PgEntityCache<X> {
    /// The adapter on an executor and a table chosen by the caller.
    pub const fn with_executor(exec: X, layout: PgLayout) -> Self {
        Self { exec, layout }
    }

    pub const fn executor(&self) -> &X {
        &self.exec
    }
}

impl<X: PgExecutor> EntityCache for PgEntityCache<X> {
    fn available(&self) -> bool {
        true
    }

    fn ensure(&self) -> Result<(), CacheError> {
        self.exec.prepare(&self.layout.schema_sql())
    }

    fn get(
        &self,
        scope: &str,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<Option<EntityRow>, CacheError> {
        let (t, s) = (self.layout.table, self.layout.scope_column);
        self.exec.transaction(CacheOp::Read, |tx| {
            tx.query_opt(
                &format!(
                    "SELECT {COLS} FROM {t} \
                     WHERE {s} = $1 AND entity_type = $2 AND entity_id = $3"
                ),
                &[&scope, &entity_type, &entity_id],
            )
            .map(|r| r.as_ref().map(row))
        })
    }

    fn find_by_name(
        &self,
        scope: &str,
        entity_type: &str,
        needle: &str,
        fuzzy: bool,
    ) -> Result<Vec<EntityRow>, CacheError> {
        let (t, s) = (self.layout.table, self.layout.scope_column);
        // As in SQLite: no escape character in the LIKE.
        let (cmp, pattern) = if fuzzy {
            ("LIKE $3 ESCAPE ''", format!("%{needle}%"))
        } else {
            ("= $3", needle.to_string())
        };
        self.exec.transaction(CacheOp::Query, |tx| {
            tx.query(
                &format!(
                    "SELECT {COLS} FROM {t} \
                     WHERE {s} = $1 AND entity_type = $2 AND lower(name) {cmp} \
                     ORDER BY seq, entity_id"
                ),
                &[&scope, &entity_type, &pattern],
            )
            .map(|rows| rows.iter().map(row).collect())
        })
    }

    /// Deletes and rewrites every row in the same transaction, like the
    /// replace-by-key of the SQLite cache: the updated row gets a new `seq` and
    /// goes to the end of the write order. This way neither the table's primary
    /// key nor the permission on the sequence is needed.
    fn upsert_batch(
        &self,
        scope: &str,
        entity_type: &str,
        entries: &[EntityRow],
        now: f64,
    ) -> Result<usize, CacheError> {
        if entries.is_empty() {
            return Ok(0);
        }
        let (t, s) = (self.layout.table, self.layout.scope_column);
        self.exec.transaction(CacheOp::Write, |tx| {
            let del = tx.prepare(&format!(
                "DELETE FROM {t} WHERE {s} = $1 AND entity_type = $2 AND entity_id = $3"
            ))?;
            let ins = tx.prepare(&format!(
                "INSERT INTO {t} \
                 ({s}, entity_type, entity_id, name, parent_id, subtype, status, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"
            ))?;
            for e in entries {
                tx.execute(&del, &[&scope, &entity_type, &e.entity_id])?;
                tx.execute(
                    &ins,
                    &[
                        &scope,
                        &entity_type,
                        &e.entity_id,
                        &e.name,
                        &e.parent_id,
                        &e.subtype,
                        &e.status,
                        &now,
                    ],
                )?;
            }
            Ok(entries.len())
        })
    }

    fn delete_missing(
        &self,
        scope: &str,
        entity_type: &str,
        keep_ids: &[String],
    ) -> Result<usize, CacheError> {
        let (t, s) = (self.layout.table, self.layout.scope_column);
        let n = self.exec.transaction(CacheOp::Write, |tx| {
            if keep_ids.is_empty() {
                tx.execute(
                    &format!("DELETE FROM {t} WHERE {s} = $1 AND entity_type = $2"),
                    &[&scope, &entity_type],
                )
            } else {
                tx.execute(
                    &format!(
                        "DELETE FROM {t} WHERE {s} = $1 AND entity_type = $2 \
                         AND NOT (entity_id = ANY($3))"
                    ),
                    &[&scope, &entity_type, &keep_ids],
                )
            }
        })?;
        Ok(usize::try_from(n).unwrap_or(usize::MAX))
    }

    fn oldest_update(&self, scope: &str, entity_type: &str) -> Result<Option<f64>, CacheError> {
        let (t, s) = (self.layout.table, self.layout.scope_column);
        self.exec.transaction(CacheOp::Read, |tx| {
            tx.query_one(
                &format!("SELECT MIN(updated_at) FROM {t} WHERE {s} = $1 AND entity_type = $2"),
                &[&scope, &entity_type],
            )
            .map(|r| r.get(0))
        })
    }
}
