//! "Scope, type, id → name" cache of a service's entities: the
//! [`EntityCache`] trait, the [`EntityRow`] row, the [`CacheError`] error and
//! an in-memory implementation. The scope is what separates two sets of
//! entities (for Google Ads, the account id). The database adapters live in
//! the `activemind-cache` crate.

use std::fmt;
use std::sync::Mutex;

/// The operation that failed, for the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheOp {
    Open,
    Query,
    Read,
    Write,
    Migrate,
}

impl fmt::Display for CacheOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Open => "open",
            Self::Query => "query",
            Self::Read => "read",
            Self::Write => "write",
            Self::Migrate => "migrate",
        })
    }
}

#[derive(Debug)]
pub enum CacheError {
    /// The cache does not exist yet (missing file): not an error for a reader.
    NotAvailable {
        store: &'static str,
    },
    /// Driver error, with the operation it was running.
    Backend {
        store: &'static str,
        op: CacheOp,
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    Io(std::io::Error),
}

impl CacheError {
    /// Convenience constructor for adapters.
    pub fn backend(
        store: &'static str,
        op: CacheOp,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self::Backend {
            store,
            op,
            source: source.into(),
        }
    }
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAvailable { store } => write!(f, "{store} not available"),
            Self::Backend { store, op, source } => write!(f, "{store} {op} failed: {source}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend { source, .. } => Some(source.as_ref()),
            Self::Io(e) => Some(e),
            Self::NotAvailable { .. } => None,
        }
    }
}

impl From<std::io::Error> for CacheError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<CacheError> for String {
    fn from(e: CacheError) -> Self {
        e.to_string()
    }
}

/// An entity without its scope and type key.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EntityRow {
    pub entity_id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub subtype: Option<String>,
    pub status: Option<String>,
}

pub trait EntityCache: Send + Sync {
    /// "Missing DB ≠ error": pure readers answer "no match" without creating
    /// the file.
    fn available(&self) -> bool;
    /// Makes the store writable (SQLite: directory + file + WAL + idempotent
    /// DDL). On error the caller falls back to the in-memory cache.
    fn ensure(&self) -> Result<(), CacheError>;
    /// Lookup by ID within the scope.
    fn get(
        &self,
        scope: &str,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<Option<EntityRow>, CacheError>;
    /// Match by name: `needle` is ALREADY lowercased by the caller; `fuzzy` =
    /// substring (`LIKE %needle%`), otherwise equality on `lower(name)`
    /// (ASCII-only in SQLite: known quirk).
    fn find_by_name(
        &self,
        scope: &str,
        entity_type: &str,
        needle: &str,
        fuzzy: bool,
    ) -> Result<Vec<EntityRow>, CacheError>;
    /// Upsert by key (scope, type, id) with `updated_at = now`; returns the
    /// number of entries.
    fn upsert_batch(
        &self,
        scope: &str,
        entity_type: &str,
        entries: &[EntityRow],
        now: f64,
    ) -> Result<usize, CacheError>;
    /// Deletes the rows of the scope not in `keep_ids` (all of them if empty);
    /// returns the number of rows removed.
    fn delete_missing(
        &self,
        scope: &str,
        entity_type: &str,
        keep_ids: &[String],
    ) -> Result<usize, CacheError>;
    /// `MIN(updated_at)` of the scope, `None` if empty.
    fn oldest_update(&self, scope: &str, entity_type: &str) -> Result<Option<f64>, CacheError>;
}

struct MemRow {
    scope: String,
    entity_type: String,
    row: EntityRow,
    updated_at: f64,
}

#[derive(Default)]
pub struct MemoryEntityCache {
    rows: Mutex<Vec<MemRow>>,
}

impl MemoryEntityCache {
    pub fn new() -> Self {
        Self::default()
    }
}

impl EntityCache for MemoryEntityCache {
    fn available(&self) -> bool {
        true
    }

    fn ensure(&self) -> Result<(), CacheError> {
        Ok(())
    }

    fn get(
        &self,
        scope: &str,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<Option<EntityRow>, CacheError> {
        let rows = self.rows.lock().expect("entity cache lock");
        Ok(rows
            .iter()
            .find(|m| {
                m.scope == scope && m.entity_type == entity_type && m.row.entity_id == entity_id
            })
            .map(|m| m.row.clone()))
    }

    fn find_by_name(
        &self,
        scope: &str,
        entity_type: &str,
        needle: &str,
        fuzzy: bool,
    ) -> Result<Vec<EntityRow>, CacheError> {
        let rows = self.rows.lock().expect("entity cache lock");
        Ok(rows
            .iter()
            .filter(|m| {
                if m.scope != scope || m.entity_type != entity_type {
                    return false;
                }
                let row_name = m.row.name.to_lowercase();
                if fuzzy {
                    row_name.contains(needle)
                } else {
                    row_name == needle
                }
            })
            .map(|m| m.row.clone())
            .collect())
    }

    fn upsert_batch(
        &self,
        scope: &str,
        entity_type: &str,
        entries: &[EntityRow],
        now: f64,
    ) -> Result<usize, CacheError> {
        let mut rows = self.rows.lock().expect("entity cache lock");
        for e in entries {
            let existing = rows.iter_mut().find(|m| {
                m.scope == scope && m.entity_type == entity_type && m.row.entity_id == e.entity_id
            });
            match existing {
                Some(m) => {
                    m.row = e.clone();
                    m.updated_at = now;
                }
                None => rows.push(MemRow {
                    scope: scope.to_string(),
                    entity_type: entity_type.to_string(),
                    row: e.clone(),
                    updated_at: now,
                }),
            }
        }
        Ok(entries.len())
    }

    fn delete_missing(
        &self,
        scope: &str,
        entity_type: &str,
        keep_ids: &[String],
    ) -> Result<usize, CacheError> {
        let mut rows = self.rows.lock().expect("entity cache lock");
        let before = rows.len();
        rows.retain(|m| {
            m.scope != scope || m.entity_type != entity_type || keep_ids.contains(&m.row.entity_id)
        });
        Ok(before - rows.len())
    }

    fn oldest_update(&self, scope: &str, entity_type: &str) -> Result<Option<f64>, CacheError> {
        let rows = self.rows.lock().expect("entity cache lock");
        Ok(rows
            .iter()
            .filter(|m| m.scope == scope && m.entity_type == entity_type)
            .map(|m| m.updated_at)
            .fold(None, |acc, v| Some(acc.map_or(v, |a: f64| a.min(v)))))
    }
}

/// The checks every [`EntityCache`] adapter must pass: whoever writes one
/// calls them from its own tests, with an empty cache on every run.
pub mod contract {
    use super::{EntityCache, EntityRow};

    fn row(id: &str, name: &str) -> EntityRow {
        EntityRow {
            entity_id: id.into(),
            name: name.into(),
            parent_id: Some("p".into()),
            subtype: Some("SEARCH".into()),
            status: Some("ENABLED".into()),
        }
    }

    /// `make` builds an EMPTY, isolated cache on every call.
    pub fn entity_cache_contract(make: &dyn Fn() -> Box<dyn EntityCache>) {
        ensure_then_lookup(make);
        upsert_pruning_and_oldest(make);
    }

    fn ensure_then_lookup(make: &dyn Fn() -> Box<dyn EntityCache>) {
        let s = make();
        s.ensure().unwrap();
        s.ensure().unwrap();
        assert!(s.available());
        assert!(s.get("1", "campaign", "11").unwrap().is_none());
        assert!(s.oldest_update("1", "campaign").unwrap().is_none());
        s.upsert_batch(
            "1",
            "campaign",
            &[
                row("11", "Brand IT"),
                row("12", "brand it"),
                row("13", "Shopping"),
            ],
            100.0,
        )
        .unwrap();
        assert_eq!(
            s.get("1", "campaign", "11").unwrap().unwrap().name,
            "Brand IT"
        );
        // Different scope: invisible.
        assert!(s.get("2", "campaign", "11").unwrap().is_none());
        assert!(s.get("1", "ad_group", "11").unwrap().is_none());
        // Exact name (needle lowercased by the caller), insertion order.
        let ids: Vec<String> = s
            .find_by_name("1", "campaign", "brand it", false)
            .unwrap()
            .into_iter()
            .map(|r| r.entity_id)
            .collect();
        assert_eq!(ids, ["11", "12"]);
        let fuzzy = s.find_by_name("1", "campaign", "shop", true).unwrap();
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].entity_id, "13");
        assert!(s
            .find_by_name("1", "campaign", "shop", false)
            .unwrap()
            .is_empty());
    }

    fn upsert_pruning_and_oldest(make: &dyn Fn() -> Box<dyn EntityCache>) {
        let s = make();
        s.ensure().unwrap();
        assert_eq!(s.upsert_batch("1", "campaign", &[], 1.0).unwrap(), 0);
        assert_eq!(
            s.upsert_batch("1", "campaign", &[row("11", "A"), row("12", "B")], 10.0)
                .unwrap(),
            2
        );
        // Upsert: same key → updated, `updated_at` = the new now.
        s.upsert_batch("1", "campaign", &[row("11", "A2")], 20.0)
            .unwrap();
        assert_eq!(s.get("1", "campaign", "11").unwrap().unwrap().name, "A2");
        assert_eq!(s.oldest_update("1", "campaign").unwrap(), Some(10.0));
        // Pruning: only the id to keep remains; other scopes untouched.
        s.upsert_batch("2", "campaign", &[row("99", "Z")], 5.0)
            .unwrap();
        assert_eq!(
            s.delete_missing("1", "campaign", &["11".into()]).unwrap(),
            1
        );
        assert!(s.get("1", "campaign", "12").unwrap().is_none());
        assert!(s.get("2", "campaign", "99").unwrap().is_some());
        assert_eq!(s.oldest_update("1", "campaign").unwrap(), Some(20.0));
        // empty keep = the whole scope.
        assert_eq!(s.delete_missing("1", "campaign", &[]).unwrap(), 1);
        assert!(s.oldest_update("1", "campaign").unwrap().is_none());
        assert_eq!(s.delete_missing("1", "campaign", &[]).unwrap(), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_in_memory() {
        contract::entity_cache_contract(&|| Box::new(MemoryEntityCache::new()));
    }

    #[test]
    fn the_error_messages_are_stable() {
        let e = CacheError::NotAvailable {
            store: "entities.sqlite",
        };
        assert_eq!(e.to_string(), "entities.sqlite not available");
        let e = CacheError::backend("entities.sqlite", CacheOp::Read, "boom");
        assert_eq!(String::from(e), "entities.sqlite read failed: boom");
    }
}
