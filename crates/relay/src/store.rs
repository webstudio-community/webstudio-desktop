//! Durable state of one instance: sessions, project copies and unsent changes.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;

use crate::cookies::now;

pub struct Store {
    connection: Mutex<Connection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    /// Nothing wrong; unsent changes may still be waiting for the network.
    Ok,
    /// The project also changed on the server.
    Conflict,
    /// The instance wants the person to log in again.
    Login,
    /// The instance was updated: the builder has to be opened online once.
    Reload,
    /// The instance refused a change.
    Refused,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Conflict => "conflict",
            Self::Login => "login",
            Self::Reload => "reload",
            Self::Refused => "refused",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "conflict" => Self::Conflict,
            "login" => Self::Login,
            "reload" => Self::Reload,
            "refused" => Self::Refused,
            _ => Self::Ok,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Project {
    pub id: String,
    pub title: String,
    /// Last known server state, without the pending changes.
    pub base: Option<Value>,
    pub base_version: i64,
    /// Server state found during a conflict.
    pub server: Option<Value>,
    pub status: Status,
    pub message: String,
    pub last_transaction: Option<String>,
    pub last_publish: Option<Value>,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub seq: i64,
    pub input: Value,
    pub auth_token: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Backup {
    pub id: i64,
    pub project_id: String,
    pub title: String,
    pub origin: String,
    pub created_at: i64,
}

fn json(text: Option<String>) -> Option<Value> {
    text.and_then(|text| serde_json::from_str(&text).ok())
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::new(Connection::open(path)?)
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::new(Connection::open_in_memory()?)
    }

    fn new(connection: Connection) -> Result<Self> {
        connection.pragma_update(None, "journal_mode", "WAL")?;
        // The builder is told "saved" on commit: it must survive a power cut.
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS cookie (
                 host TEXT NOT NULL, name TEXT NOT NULL, value TEXT NOT NULL, expires INTEGER,
                 PRIMARY KEY (host, name));
             CREATE TABLE IF NOT EXISTS project (
                 id TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '', base TEXT,
                 base_version INTEGER NOT NULL DEFAULT 0, server TEXT,
                 status TEXT NOT NULL DEFAULT 'ok', message TEXT NOT NULL DEFAULT '',
                 last_transaction TEXT, last_publish TEXT, updated_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS queue (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT, project_id TEXT NOT NULL,
                 input TEXT NOT NULL, auth_token TEXT, created_at INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS queue_project ON queue (project_id, seq);
             CREATE TABLE IF NOT EXISTS backup (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, project_id TEXT NOT NULL,
                 title TEXT NOT NULL, origin TEXT NOT NULL, data TEXT NOT NULL,
                 created_at INTEGER NOT NULL);",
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

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row("SELECT value FROM meta WHERE key = ?", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.lock().execute(
            "INSERT INTO meta VALUES (?1, ?2) ON CONFLICT DO UPDATE SET value = ?2",
            [key, value],
        )?;
        Ok(())
    }

    pub fn cookies(&self, host: &str, now: i64) -> Result<Vec<(String, String)>> {
        let connection = self.lock();
        let mut statement = connection.prepare_cached(
            "SELECT name, value FROM cookie
             WHERE host = ? AND (expires IS NULL OR expires > ?) ORDER BY name",
        )?;
        let rows = statement.query_map(params![host, now], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_cookie(
        &self,
        host: &str,
        name: &str,
        value: &str,
        expires: Option<i64>,
    ) -> Result<()> {
        self.lock().execute(
            "INSERT OR REPLACE INTO cookie VALUES (?, ?, ?, ?)",
            params![host, name, value, expires],
        )?;
        Ok(())
    }

    pub fn delete_cookie(&self, host: &str, name: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM cookie WHERE host = ? AND name = ?",
            [host, name],
        )?;
        Ok(())
    }

    pub fn project(&self, id: &str) -> Result<Option<Project>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT id, title, base, base_version, server, status, message,
                        last_transaction, last_publish, updated_at
                 FROM project WHERE id = ?",
                [id],
                |row| {
                    Ok(Project {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        base: json(row.get(2)?),
                        base_version: row.get(3)?,
                        server: json(row.get(4)?),
                        status: Status::parse(&row.get::<_, String>(5)?),
                        message: row.get(6)?,
                        last_transaction: row.get(7)?,
                        last_publish: json(row.get(8)?),
                        updated_at: row.get(9)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn project_ids(&self) -> Result<Vec<String>> {
        let connection = self.lock();
        let mut statement =
            connection.prepare_cached("SELECT id FROM project ORDER BY updated_at DESC")?;
        let rows = statement.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn project_status(&self, id: &str) -> Result<Status> {
        let status: Option<String> = self
            .lock()
            .query_row("SELECT status FROM project WHERE id = ?", [id], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(status.map_or(Status::Ok, |status| Status::parse(&status)))
    }

    /// Records a fresh server state and clears any earlier problem.
    pub fn set_base(&self, id: &str, base: Option<&Value>, version: i64) -> Result<()> {
        let title = base
            .and_then(|base| base["project"]["title"].as_str())
            .map(str::to_owned);
        self.lock().execute(
            "INSERT INTO project (id, title, base, base_version, updated_at)
             VALUES (?1, coalesce(?2, ''), ?3, ?4, ?5)
             ON CONFLICT DO UPDATE SET title = coalesce(?2, title), base = ?3, base_version = ?4,
                 server = NULL, status = 'ok', message = '', updated_at = ?5",
            params![id, title, base.map(Value::to_string), version, now()],
        )?;
        Ok(())
    }

    pub fn set_status(
        &self,
        id: &str,
        status: Status,
        message: &str,
        server: Option<&Value>,
    ) -> Result<()> {
        self.lock().execute(
            "UPDATE project SET status = ?2, message = ?3, server = ?4 WHERE id = ?1",
            params![id, status.as_str(), message, server.map(Value::to_string)],
        )?;
        Ok(())
    }

    pub fn set_last_publish(&self, id: &str, input: &Value) -> Result<()> {
        self.lock().execute(
            "UPDATE project SET last_publish = ?2 WHERE id = ?1",
            params![id, input.to_string()],
        )?;
        Ok(())
    }

    /// Durable once this returns.
    pub fn enqueue(
        &self,
        id: &str,
        input: &Value,
        auth_token: Option<&str>,
        last_transaction: &str,
    ) -> Result<()> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        transaction.execute(
            "INSERT INTO queue (project_id, input, auth_token, created_at) VALUES (?, ?, ?, ?)",
            params![id, input.to_string(), auth_token, now()],
        )?;
        transaction.execute(
            "UPDATE project SET last_transaction = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, last_transaction, now()],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn pending(&self, id: &str) -> Result<i64> {
        Ok(self.lock().query_row(
            "SELECT count(*) FROM queue WHERE project_id = ?",
            [id],
            |row| row.get(0),
        )?)
    }

    pub fn entries(&self, id: &str) -> Result<Vec<Entry>> {
        self.read_entries(id, -1)
    }

    pub fn first_entry(&self, id: &str) -> Result<Option<Entry>> {
        Ok(self.read_entries(id, 1)?.pop())
    }

    fn read_entries(&self, id: &str, limit: i64) -> Result<Vec<Entry>> {
        let connection = self.lock();
        let mut statement = connection.prepare_cached(
            "SELECT seq, input, auth_token FROM queue WHERE project_id = ? ORDER BY seq LIMIT ?",
        )?;
        let rows = statement.query_map(params![id, limit], |row| {
            Ok((row.get(0)?, row.get::<_, String>(1)?, row.get(2)?))
        })?;
        rows.map(|row| {
            let (seq, input, auth_token) = row?;
            Ok(Entry {
                seq,
                input: serde_json::from_str(&input)?,
                auth_token,
            })
        })
        .collect()
    }

    /// Moves a saved change from the queue into the base copy, atomically.
    pub fn commit_entry(
        &self,
        id: &str,
        seq: i64,
        base: Option<&Value>,
        version: i64,
    ) -> Result<()> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM queue WHERE seq = ?", [seq])?;
        transaction.execute(
            "UPDATE project SET base = ?2, base_version = ?3, server = NULL, status = 'ok',
                 message = '' WHERE id = ?1",
            params![id, base.map(Value::to_string), version],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Archives `data` and rebases the project on `base` in one step, so that
    /// a crash can never drop changes that are not archived.
    pub fn rebase(
        &self,
        project: &Project,
        backup: (&str, &Value),
        base: &Value,
        version: i64,
        drop_pending: bool,
    ) -> Result<()> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        transaction.execute(
            "INSERT INTO backup (project_id, title, origin, data, created_at) VALUES (?, ?, ?, ?, ?)",
            params![project.id, project.title, backup.0, backup.1.to_string(), now()],
        )?;
        if drop_pending {
            transaction.execute("DELETE FROM queue WHERE project_id = ?", [&project.id])?;
        }
        transaction.execute(
            "UPDATE project SET base = ?2, base_version = ?3, server = NULL, status = 'ok',
                 message = '' WHERE id = ?1",
            params![project.id, base.to_string(), version],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn delete_entry(&self, seq: i64) -> Result<()> {
        self.lock()
            .execute("DELETE FROM queue WHERE seq = ?", [seq])?;
        Ok(())
    }

    pub fn backups(&self) -> Result<Vec<Backup>> {
        let connection = self.lock();
        let mut statement = connection.prepare_cached(
            "SELECT id, project_id, title, origin, created_at FROM backup ORDER BY id DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Backup {
                id: row.get(0)?,
                project_id: row.get(1)?,
                title: row.get(2)?,
                origin: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn backup_data(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row("SELECT data FROM backup WHERE id = ?", [id], |row| {
                row.get(0)
            })
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_unsent_changes_across_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.db");
        {
            let store = Store::open(&path).unwrap();
            store
                .set_base("p", Some(&json!({"project": {"title": "Site"}})), 4)
                .unwrap();
            store.enqueue("p", &json!({"n": 1}), None, "t1").unwrap();
            store
                .enqueue("p", &json!({"n": 2}), Some("token"), "t2")
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let project = store.project("p").unwrap().unwrap();
        assert_eq!((project.title.as_str(), project.base_version), ("Site", 4));
        assert_eq!(project.last_transaction.as_deref(), Some("t2"));
        let entries = store.entries("p").unwrap();
        assert_eq!(
            entries.iter().map(|e| &e.input["n"]).collect::<Vec<_>>(),
            [1, 2]
        );

        store
            .commit_entry("p", entries[0].seq, project.base.as_ref(), 5)
            .unwrap();
        assert_eq!(store.pending("p").unwrap(), 1);
        assert_eq!(store.project("p").unwrap().unwrap().base_version, 5);
    }

    #[test]
    fn rebase_archives_before_dropping() {
        let store = Store::in_memory().unwrap();
        store.set_base("p", Some(&json!({})), 1).unwrap();
        store.enqueue("p", &json!({}), None, "t").unwrap();
        store
            .set_status("p", Status::Conflict, "", Some(&json!({"s": 1})))
            .unwrap();
        let project = store.project("p").unwrap().unwrap();
        store
            .rebase(
                &project,
                ("local", &json!({"mine": 1})),
                &json!({"s": 1}),
                9,
                true,
            )
            .unwrap();
        let project = store.project("p").unwrap().unwrap();
        assert_eq!((project.status, project.base_version), (Status::Ok, 9));
        assert_eq!(store.pending("p").unwrap(), 0);
        let backups = store.backups().unwrap();
        assert_eq!(backups[0].origin, "local");
        assert_eq!(
            store.backup_data(backups[0].id).unwrap().unwrap(),
            r#"{"mine":1}"#
        );
    }
}
