//! Copies of the instance's responses, used when it cannot be reached.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::Result;
use bytes::Bytes;
use rusqlite::{Connection, OptionalExtension, params};

use crate::cookies::now;

const UNUSED_AFTER_SECONDS: i64 = 90 * 24 * 60 * 60;

pub struct Cache {
    connection: Mutex<Connection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cached {
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

/// `kind` separates a page from the data served at the same address.
#[derive(Debug, Clone, Copy)]
pub struct Key<'a> {
    pub host: &'a str,
    pub kind: &'a str,
    pub path: &'a str,
    pub query: &'a str,
}

impl Cache {
    pub fn open(path: &Path) -> Result<Self> {
        Self::new(Connection::open(path)?)
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::new(Connection::open_in_memory()?)
    }

    fn new(connection: Connection) -> Result<Self> {
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS response (
                 host TEXT NOT NULL, kind TEXT NOT NULL, path TEXT NOT NULL, query TEXT NOT NULL,
                 headers TEXT NOT NULL, body BLOB NOT NULL, used_at INTEGER NOT NULL,
                 PRIMARY KEY (host, kind, path, query));",
        )?;
        connection.execute(
            "DELETE FROM response WHERE used_at < ?",
            [now() - UNUSED_AFTER_SECONDS],
        )?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn put(&self, key: Key, headers: &[(String, String)], body: &[u8]) -> Result<()> {
        self.lock().execute(
            "INSERT OR REPLACE INTO response VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                key.host,
                key.kind,
                key.path,
                key.query,
                serde_json::to_string(headers)?,
                body,
                now()
            ],
        )?;
        Ok(())
    }

    pub fn contains(&self, key: Key) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT count(*) FROM response WHERE host = ? AND kind = ? AND path = ? AND query = ?",
            params![key.host, key.kind, key.path, key.query],
            |row| row.get::<_, i64>(0),
        )? > 0)
    }

    pub fn get(&self, key: Key) -> Result<Option<Cached>> {
        self.read(key, "AND query = ?4")
    }

    /// The latest response for the address, whatever its query.
    pub fn get_any_query(&self, key: Key) -> Result<Option<Cached>> {
        self.read(key, "AND ?4 IS NOT NULL")
    }

    fn read(&self, key: Key, condition: &str) -> Result<Option<Cached>> {
        let connection = self.lock();
        let found = connection
            .prepare_cached(&format!(
                "SELECT rowid, headers, body FROM response
                 WHERE host = ?1 AND kind = ?2 AND path = ?3 {condition}
                 ORDER BY used_at DESC LIMIT 1"
            ))?
            .query_row(params![key.host, key.kind, key.path, key.query], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .optional()?;
        let Some((id, headers, body)) = found else {
            return Ok(None);
        };
        connection.execute(
            "UPDATE response SET used_at = ? WHERE rowid = ?",
            [now(), id],
        )?;
        Ok(Some(Cached {
            headers: serde_json::from_str(&headers)?,
            body: body.into(),
        }))
    }

    /// Forgets everything tied to an account; the builder's own files stay.
    pub fn clear_private(&self) -> Result<()> {
        self.lock()
            .execute("DELETE FROM response WHERE host <> ''", [])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_exact_then_similar_responses() {
        let cache = Cache::in_memory().unwrap();
        let key = |query| Key {
            host: "h",
            kind: "document",
            path: "/",
            query,
        };
        cache
            .put(key("pageId=1"), &[("a".into(), "b".into())], b"one")
            .unwrap();
        assert_eq!(cache.get(key("pageId=2")).unwrap(), None);
        let found = cache.get_any_query(key("pageId=2")).unwrap().unwrap();
        assert_eq!((&found.body[..], found.headers.len()), (&b"one"[..], 1));
        assert!(cache.contains(key("pageId=1")).unwrap());

        cache
            .put(
                Key {
                    host: "",
                    ..key("")
                },
                &[],
                b"static",
            )
            .unwrap();
        cache.clear_private().unwrap();
        assert!(!cache.contains(key("pageId=1")).unwrap());
        assert!(
            cache
                .contains(Key {
                    host: "",
                    ..key("")
                })
                .unwrap()
        );
    }
}
