//! The control page and its API, under `/_relay/`.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::time::Duration;

use crate::hosts::{Instance, LocalHost};
use crate::sync::Choice;
use crate::upstream::{CallError, Upstream, navigation_headers};
use crate::{App, Session};

const MAX_BODY: usize = 64 * 1024;
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(150);

pub async fn handle(app: Arc<App>, request: Request) -> Result<Response> {
    let method = request.method().clone();
    let path = request
        .uri()
        .path()
        .trim_start_matches("/_relay")
        .trim_matches('/')
        .to_owned();
    let segments: Vec<&str> = path.split('/').collect();
    if method == Method::GET {
        return match &segments[..] {
            [""] => Ok((
                [
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-store"),
                    (
                        header::CONTENT_SECURITY_POLICY,
                        "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'",
                    ),
                ],
                include_str!("ui/index.html"),
            )
                .into_response()),
            ["api", "status"] => Ok(axum::Json(status(&app)?).into_response()),
            ["api", "backups", id] => backup(&app, id),
            _ => Ok(StatusCode::NOT_FOUND.into_response()),
        };
    }
    let body = axum::body::to_bytes(request.into_body(), MAX_BODY).await?;
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let result = match &segments[..] {
        ["api", "instance"] => connect(&app, &body).await,
        ["api", "offline"] => force_offline(&app, &body).await,
        ["api", "projects", id, action] => act(&app, id, action, &body).await,
        _ => return Ok(StatusCode::NOT_FOUND.into_response()),
    };
    Ok(match result {
        Ok(()) => axum::Json(status(&app)?).into_response(),
        Err(error) => {
            let message = json!({"message": format!("{error}")});
            (StatusCode::BAD_REQUEST, axum::Json(message)).into_response()
        }
    })
}

fn status(app: &App) -> Result<Value> {
    let Some(session) = app.session() else {
        return Ok(json!({"instance": null, "port": app.port}));
    };
    Ok(json!({
        "instance": session.upstream.instance.origin(),
        "port": app.port,
        "online": session.upstream.is_online(),
        "forcedOffline": session.upstream.is_forced_offline(),
        "projects": session.engine.summary()?,
        "backups": session.store.backups()?,
    }))
}

fn backup(app: &App, id: &str) -> Result<Response> {
    let data = match (app.session(), id.parse()) {
        (Some(session), Ok(id)) => session.store.backup_data(id)?,
        _ => None,
    };
    Ok(match data {
        Some(data) => (
            [
                (header::CONTENT_TYPE, "application/json".to_owned()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"webstudio-backup-{id}.json\""),
                ),
            ],
            data,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

async fn connect(app: &App, body: &Value) -> Result<()> {
    let instance = Instance::parse(body["address"].as_str().unwrap_or_default())?;
    // Checked with a throwaway store: a wrong address must not leave a trace.
    let directory = std::env::temp_dir().join(format!("webstudio-relay-{}", std::process::id()));
    std::fs::create_dir_all(&directory)?;
    let reachable = check(&instance, &directory).await;
    let _ = std::fs::remove_dir_all(&directory);
    reachable?;
    app.connect(instance)
}

async fn check(instance: &Instance, directory: &std::path::Path) -> Result<()> {
    let store = crate::store::Store::open(&directory.join("check.db"))?;
    let upstream = Upstream::new(instance.clone(), &store)?;
    let response = upstream
        .send(
            &store,
            Method::GET,
            &LocalHost::Dashboard,
            "/login",
            navigation_headers(),
            None,
            Some(Duration::from_secs(15)),
        )
        .await?
        .with_context(|| format!("{} does not answer.", instance.origin()))?;
    if response.status().is_success() && response.text().await?.to_lowercase().contains("webstudio")
    {
        return Ok(());
    }
    bail!("{} is not a Webstudio instance.", instance.origin())
}

async fn force_offline(app: &App, body: &Value) -> Result<()> {
    let session = app.session().context("no instance")?;
    let offline = body["offline"].as_bool().context("missing value")?;
    session.upstream.force_offline(&session.store, offline)?;
    if !offline && session.upstream.probe(&session.store).await? {
        session.engine.flush_all(true).await?;
    }
    Ok(())
}

async fn act(app: &App, project_id: &str, action: &str, body: &Value) -> Result<()> {
    let session = app.session().context("no instance")?;
    match action {
        "resolve" => {
            let choice = match body["choice"].as_str() {
                Some("mine") => Choice::Mine,
                Some("server") => Choice::Server,
                _ => bail!("missing choice"),
            };
            session.engine.resolve(project_id, choice).await
        }
        "publish" => publish(&session, project_id).await,
        _ => bail!("unknown action"),
    }
}

/// Publishes again with the settings last used in the builder.
async fn publish(session: &Session, project_id: &str) -> Result<()> {
    if !session.engine.flush(project_id).await? {
        bail!("Some changes have not reached the server yet.");
    }
    let input = session
        .store
        .project(project_id)?
        .and_then(|project| project.last_publish)
        .context("Publish once from the builder first.")?;
    let local = LocalHost::Builder {
        project_id: project_id.to_owned(),
    };
    for attempt in 0..2 {
        let answer = session
            .upstream
            .call(
                &session.store,
                &local,
                Method::POST,
                "domain.publish",
                &input,
                None,
                Some(PUBLISH_TIMEOUT),
            )
            .await;
        return match answer {
            Ok(answer) if answer["success"] == true => Ok(()),
            Ok(answer) => Err(anyhow!(
                "{}",
                answer["message"]
                    .as_str()
                    .or(answer["error"].as_str())
                    .unwrap_or("The instance refused to publish. Open the builder for details.")
            )),
            Err(CallError::Unreachable) => bail!("The instance did not answer."),
            Err(CallError::Refused { .. })
                if attempt == 0
                    && session
                        .upstream
                        .renew_session(&session.store, project_id)
                        .await? =>
            {
                continue;
            }
            Err(CallError::Refused { item, .. }) => Err(anyhow!(
                "{}",
                item["error"]["message"]
                    .as_str()
                    .unwrap_or("Log in to the instance, then try again.")
            )),
            Err(CallError::Internal(error)) => Err(error),
        };
    }
    bail!("Log in to the instance, then try again.")
}
