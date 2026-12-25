//! Accepts the builder's saves locally and replays them on the instance.
//!
//! Requests are replayed one by one. The instance adds one to the project
//! version per request, so the versions announced to the builder while offline
//! match the ones the instance hands out later.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::hosts::LocalHost;
use crate::patch;
use crate::store::{Entry, Project, Status, Store};
use crate::upstream::{CallError, Upstream};

const CONFLICT_MESSAGE: &str = "This project also changed on the server. Your changes are kept on this computer. Reload to choose what to do.";
const LOGIN_MESSAGE: &str = "Your session has expired. Your changes are kept on this computer. Reload and log in to send them.";
const RELOAD_MESSAGE: &str = "Webstudio was updated on the server. Your changes are kept on this computer. Reload to send them.";
const STALE_TAB_MESSAGE: &str =
    "The project has been edited in a different tab. Reload the page to get the latest version.";

pub struct Engine {
    pub store: Arc<Store>,
    pub upstream: Arc<Upstream>,
    locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

enum Drain {
    Done,
    Unreachable,
    Blocked(Status),
    /// The instance refused the entry `seq` with this answer.
    Refused {
        seq: i64,
        answer: Value,
    },
}

pub enum Loaded {
    Data(Value),
    /// The instance's own refusal, to pass on unchanged.
    Refused {
        status: StatusCode,
        item: Value,
    },
    /// Offline, and never opened here before.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Replay the local changes on top of the server version.
    Mine,
    /// Drop the local changes.
    Server,
}

fn mismatch(message: &str) -> Value {
    json!({"status": "version_mismatched", "errors": message})
}

fn accepted(version: i64) -> Value {
    json!({"status": "ok", "version": version})
}

fn transactions(entries: &[Entry]) -> impl Iterator<Item = &Value> {
    entries
        .iter()
        .flat_map(|entry| input_transactions(&entry.input))
}

fn input_transactions(input: &Value) -> impl Iterator<Item = &Value> {
    input["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| &entry["transaction"])
}

fn answer_message(answer: &Value) -> String {
    if let Some(errors) = answer["errors"].as_str() {
        return errors.to_owned();
    }
    let errors: Vec<_> = answer["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["errors"].as_str())
        .collect();
    if errors.is_empty() {
        "The instance refused a change.".to_owned()
    } else {
        errors.join("\n")
    }
}

/// The project as the builder must see it: server copy plus pending changes.
fn local_state(project: &Project, entries: &[Entry]) -> Result<Value> {
    let base = project.base.as_ref().context("no local copy")?;
    let mut data = patch::apply_transactions(base, transactions(entries))?;
    data["version"] = json!(project.base_version + entries.len() as i64);
    Ok(data)
}

impl Engine {
    pub fn new(store: Arc<Store>, upstream: Arc<Upstream>) -> Self {
        Self {
            store,
            upstream,
            locks: Mutex::default(),
        }
    }

    async fn lock(&self, project_id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|error| error.into_inner());
            locks.entry(project_id.to_owned()).or_default().clone()
        };
        lock.lock_owned().await
    }

    /// Handles `build.patch`. The change is on disk before anything is sent.
    pub async fn patch(&self, mut input: Value, auth_token: Option<&str>) -> Result<Value> {
        let project_id = input["projectId"]
            .as_str()
            .context("patch without project")?
            .to_owned();
        let client_version = input["version"].as_i64().context("patch without version")?;
        let last_transaction = input_transactions(&input)
            .last()
            .and_then(|transaction| transaction["id"].as_str())
            .context("patch without transaction")?
            .to_owned();

        let _guard = self.lock(&project_id).await;
        let pending = self.store.pending(&project_id)?;
        let project = self.store.project(&project_id)?;
        let known_version = project
            .as_ref()
            .map(|project| project.base_version + pending);

        // The builder repeats a save when it did not get the answer.
        if let Some(project) = &project
            && project.last_transaction.as_deref() == Some(&last_transaction)
            && known_version != Some(client_version)
        {
            return Ok(accepted(project.base_version + pending));
        }
        match known_version {
            Some(version) if version == client_version => {}
            // The server moved while this page was open and told it directly.
            None => self.store.set_base(&project_id, None, client_version)?,
            Some(version) if pending == 0 && client_version > version => {
                self.store.set_base(&project_id, None, client_version)?
            }
            Some(_) => return Ok(mismatch(STALE_TAB_MESSAGE)),
        }

        // Kept only once, next to the other headers.
        if let Some(object) = input.as_object_mut() {
            object.shift_remove("version");
        }
        self.store
            .enqueue(&project_id, &input, auth_token, &last_transaction)?;

        let status = self.store.project_status(&project_id)?;
        let drain = match status {
            Status::Conflict | Status::Refused => Drain::Blocked(status),
            _ if self.upstream.is_online() => self.drain(&project_id).await?,
            _ => Drain::Unreachable,
        };
        Ok(match drain {
            Drain::Done | Drain::Unreachable => {
                let project = self
                    .store
                    .project(&project_id)?
                    .context("project vanished")?;
                accepted(project.base_version + self.store.pending(&project_id)?)
            }
            Drain::Blocked(Status::Conflict) => mismatch(CONFLICT_MESSAGE),
            Drain::Blocked(Status::Login) => {
                json!({"status": "authorization_error", "errors": LOGIN_MESSAGE})
            }
            Drain::Blocked(Status::Reload) => mismatch(RELOAD_MESSAGE),
            Drain::Blocked(_) => mismatch(
                &self
                    .store
                    .project(&project_id)?
                    .map(|p| p.message)
                    .unwrap_or_default(),
            ),
            Drain::Refused { seq, answer } => {
                if self
                    .store
                    .first_entry(&project_id)?
                    .is_some_and(|entry| entry.seq == seq)
                    && self.store.pending(&project_id)? == 1
                {
                    // The builder is waiting for this very answer: it handles it.
                    self.store.delete_entry(seq)?;
                    if answer["status"] == "partial" {
                        let version = answer["version"].as_i64().unwrap_or(client_version);
                        self.store.set_base(&project_id, None, version)?;
                    }
                    answer
                } else {
                    let message = answer_message(&answer);
                    self.store
                        .set_status(&project_id, Status::Refused, &message, None)?;
                    mismatch(&message)
                }
            }
        })
    }

    /// Handles `build.loadData`.
    pub async fn load(&self, project_id: &str, auth_token: Option<&str>) -> Result<Loaded> {
        let _guard = self.lock(project_id).await;
        if self.upstream.is_online() {
            if self.store.pending(project_id)? > 0
                && !matches!(
                    self.store.project_status(project_id)?,
                    Status::Conflict | Status::Refused
                )
            {
                self.drain_or_flag(project_id).await?;
            }
            if self.store.pending(project_id)? == 0 {
                match self.fetch(project_id, auth_token).await {
                    Ok(data) => {
                        self.store_base(project_id, &data)?;
                        return Ok(Loaded::Data(data));
                    }
                    Err(CallError::Unreachable) => {}
                    Err(CallError::Refused { status, item }) => {
                        return Ok(Loaded::Refused { status, item });
                    }
                    Err(CallError::Internal(error)) => return Err(error),
                }
            }
        }
        let Some(project) = self.store.project(project_id)? else {
            return Ok(Loaded::Unavailable);
        };
        if project.base.is_none() {
            return Ok(Loaded::Unavailable);
        }
        let entries = self.store.entries(project_id)?;
        Ok(Loaded::Data(local_state(&project, &entries)?))
    }

    /// Sends what is pending. Returns whether nothing is left.
    pub async fn flush(&self, project_id: &str) -> Result<bool> {
        let _guard = self.lock(project_id).await;
        if self.store.pending(project_id)? > 0
            && self.store.project_status(project_id)? != Status::Conflict
            && self.upstream.is_online()
        {
            self.drain_or_flag(project_id).await?;
        }
        Ok(self.store.pending(project_id)? == 0)
    }

    async fn fetch(&self, project_id: &str, auth_token: Option<&str>) -> Result<Value, CallError> {
        let local = LocalHost::Builder {
            project_id: project_id.to_owned(),
        };
        let input = json!({"projectId": project_id});
        self.upstream
            .call(
                &self.store,
                &local,
                Method::GET,
                "build.loadData",
                &input,
                auth_token,
                None,
            )
            .await
    }

    fn store_base(&self, project_id: &str, data: &Value) -> Result<()> {
        let version = data["version"]
            .as_i64()
            .context("project data without version")?;
        self.store.set_base(project_id, Some(data), version)
    }

    async fn drain_or_flag(&self, project_id: &str) -> Result<()> {
        if let Drain::Refused { answer, .. } = self.drain(project_id).await? {
            self.store
                .set_status(project_id, Status::Refused, &answer_message(&answer), None)?;
        }
        Ok(())
    }

    /// Sends the pending changes in order. The project must be locked.
    async fn drain(&self, project_id: &str) -> Result<Drain> {
        let mut renewed = false;
        while let Some(entry) = self.store.first_entry(project_id)? {
            let project = self.store.project(project_id)?.context("unknown project")?;
            let answer = match self.send(&project, &entry).await {
                Ok(answer) => answer,
                Err(CallError::Unreachable) => return Ok(Drain::Unreachable),
                Err(CallError::Internal(error)) => return Err(error),
                Err(CallError::Refused { status, item }) => {
                    let unauthorized =
                        matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
                    if unauthorized {
                        json!({"status": "authorization_error"})
                    } else {
                        let message = item["error"]["message"].as_str().unwrap_or("Unknown error");
                        json!({"status": "error", "errors": message})
                    }
                }
            };
            match answer["status"].as_str() {
                Some("ok") => {
                    let version = answer["version"]
                        .as_i64()
                        .unwrap_or(project.base_version + 1);
                    // The instance has the change: a failure here only means
                    // that the local copy has to be downloaded again.
                    let base = project.base.as_ref().and_then(|base| {
                        let mut base =
                            patch::apply_transactions(base, input_transactions(&entry.input))
                                .ok()?;
                        base["version"] = json!(version);
                        Some(base)
                    });
                    self.store
                        .commit_entry(project_id, entry.seq, base.as_ref(), version)?;
                }
                Some("authorization_error") => {
                    if !renewed && entry.auth_token.is_none() {
                        renewed = true;
                        if self.upstream.renew_session(&self.store, project_id).await? {
                            continue;
                        }
                        if !self.upstream.is_online() {
                            return Ok(Drain::Unreachable);
                        }
                    }
                    self.store
                        .set_status(project_id, Status::Login, LOGIN_MESSAGE, None)?;
                    return Ok(Drain::Blocked(Status::Login));
                }
                Some("version_mismatched") => {
                    let server = match self.fetch(project_id, entry.auth_token.as_deref()).await {
                        Ok(server) => server,
                        Err(CallError::Unreachable) => return Ok(Drain::Unreachable),
                        Err(CallError::Internal(error)) => return Err(error),
                        Err(CallError::Refused { .. }) => Value::Null,
                    };
                    // Same project version: only the application version differs.
                    if server.is_null() || server["version"].as_i64() == Some(project.base_version)
                    {
                        self.store
                            .set_status(project_id, Status::Reload, RELOAD_MESSAGE, None)?;
                        return Ok(Drain::Blocked(Status::Reload));
                    }
                    self.store.set_status(
                        project_id,
                        Status::Conflict,
                        CONFLICT_MESSAGE,
                        Some(&server),
                    )?;
                    return Ok(Drain::Blocked(Status::Conflict));
                }
                _ => {
                    return Ok(Drain::Refused {
                        seq: entry.seq,
                        answer,
                    });
                }
            }
        }
        // Without a base the project could not be opened offline.
        if self
            .store
            .project(project_id)?
            .is_some_and(|project| project.base.is_none())
            && let Ok(data) = self.fetch(project_id, None).await
        {
            self.store_base(project_id, &data)?;
        }
        Ok(Drain::Done)
    }

    async fn send(&self, project: &Project, entry: &Entry) -> Result<Value, CallError> {
        let mut input = entry.input.clone();
        input["version"] = json!(project.base_version);
        // Changes made before an update of the instance are sent as its
        // current version, known once the builder was opened online again.
        if let Some(version) = self.upstream.client_version(&self.store)? {
            input["appVersion"] = json!(version);
        }
        let local = LocalHost::Builder {
            project_id: project.id.clone(),
        };
        self.upstream
            .call(
                &self.store,
                &local,
                Method::POST,
                "build.patch",
                &input,
                entry.auth_token.as_deref(),
                None,
            )
            .await
    }

    /// Settles a conflict or a refused change. The version that is replaced
    /// is archived first.
    pub async fn resolve(&self, project_id: &str, choice: Choice) -> Result<()> {
        let _guard = self.lock(project_id).await;
        let project = self.store.project(project_id)?.context("unknown project")?;
        let entries = self.store.entries(project_id)?;
        let auth_token = entries.first().and_then(|entry| entry.auth_token.clone());
        let server = match self.fetch(project_id, auth_token.as_deref()).await {
            Ok(server) => server,
            Err(CallError::Unreachable) => bail!("The instance cannot be reached."),
            Err(CallError::Refused { .. }) => bail!("Log in to the instance, then try again."),
            Err(CallError::Internal(error)) => return Err(error),
        };
        let version = server["version"]
            .as_i64()
            .context("project data without version")?;
        match choice {
            Choice::Mine => {
                patch::apply_transactions(&server, transactions(&entries)).context(
                    "Your changes no longer fit the server version: an element they edit was deleted.",
                )?;
                self.store
                    .rebase(&project, ("server", &server), &server, version, false)?;
                self.drain_or_flag(project_id).await?;
            }
            Choice::Server => {
                // The raw changes are archived when they cannot be applied.
                let local = local_state(&project, &entries).unwrap_or_else(|_| {
                    json!({"base": project.base, "changes": transactions(&entries).collect::<Vec<_>>()})
                });
                self.store
                    .rebase(&project, ("local", &local), &server, version, true)?;
            }
        }
        Ok(())
    }

    /// Sends every project's pending changes. Those waiting for a login or an
    /// update are only tried again with `retry_blocked`.
    pub async fn flush_all(&self, retry_blocked: bool) -> Result<()> {
        for project_id in self.store.project_ids()? {
            let due = match self.store.project_status(&project_id)? {
                Status::Ok => true,
                Status::Login | Status::Reload => retry_blocked,
                Status::Conflict | Status::Refused => false,
            };
            if !due || self.store.pending(&project_id)? == 0 {
                continue;
            }
            if let Err(error) = self.flush(&project_id).await {
                tracing::warn!(%project_id, %error, "cannot send the changes");
            }
        }
        Ok(())
    }

    /// What the control page shows about each project.
    pub fn summary(&self) -> Result<Value> {
        let mut projects = Vec::new();
        for id in self.store.project_ids()? {
            let Some(project) = self.store.project(&id)? else {
                continue;
            };
            let entries = self.store.entries(&id)?;
            let overlap = match (&project.base, &project.server) {
                (Some(base), Some(server)) => {
                    patch::overlap(base, server, transactions(&entries)).len()
                }
                _ => 0,
            };
            projects.push(json!({
                "id": project.id,
                "title": project.title,
                "status": project.status,
                "message": project.message,
                "pending": entries.len(),
                "overlap": overlap,
                "availableOffline": project.base.is_some(),
                "canPublish": project.last_publish.is_some(),
                "updatedAt": project.updated_at,
            }));
        }
        Ok(projects.into())
    }
}
