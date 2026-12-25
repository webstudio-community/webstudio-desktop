//! Downloads ahead of time what the builder only loads on demand.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::Result;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use bytes::Bytes;
use futures_util::StreamExt;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use regex::Regex;
use serde_json::Value;

use crate::Session;
use crate::cache::Key;
use crate::hosts::LocalHost;

const PREFETCHED: &str = "prefetchedManifest";
const CONCURRENCY: usize = 6;
const TIMEOUT: Duration = Duration::from_secs(120);
const PATH: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

static MANIFEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/assets/(manifest-[\w-]+\.js)").unwrap());
static FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:\./|assets/)([\w.$~()-]+\.(?:js|css|woff2|wasm|svg|png|webp|avif))\b"#)
        .unwrap()
});

async fn download(
    session: &Session,
    local: &LocalHost,
    host: &str,
    path: &str,
    query: &str,
) -> Result<Option<Bytes>> {
    let encoded = utf8_percent_encode(path, PATH);
    let url = if query.is_empty() {
        encoded.to_string()
    } else {
        format!("{encoded}?{query}")
    };
    let headers = HeaderMap::from_iter([(
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("same-origin"),
    )]);
    let response = session
        .upstream
        .send(
            &session.store,
            Method::GET,
            local,
            &url,
            headers,
            None,
            Some(TIMEOUT),
        )
        .await?;
    let Some(response) = response.filter(|response| response.status() == StatusCode::OK) else {
        return Ok(None);
    };
    let headers: Vec<_> = [header::CONTENT_TYPE, header::CACHE_CONTROL]
        .iter()
        .filter_map(|name| {
            Some((
                name.to_string(),
                response.headers().get(name)?.to_str().ok()?.to_owned(),
            ))
        })
        .collect();
    let body = response.bytes().await?;
    session.cache.put(
        Key {
            host,
            kind: "data",
            path,
            query,
        },
        &headers,
        &body,
    )?;
    Ok(Some(body))
}

/// Every script of the builder, including panels that were never opened.
pub fn builder(session: Arc<Session>, html: &[u8]) {
    let html = String::from_utf8_lossy(html);
    let Some(manifest) = MANIFEST
        .captures(&html)
        .map(|captures| captures[1].to_owned())
    else {
        return;
    };
    if session.store.meta(PREFETCHED).ok().flatten().as_ref() == Some(&manifest)
        || !session.start_prefetch(&manifest)
    {
        return;
    }
    tokio::spawn(async move {
        match crawl(&session, &manifest).await {
            Ok(Some(count)) => {
                tracing::info!(count, "builder ready for offline use");
                let _ = session.store.set_meta(PREFETCHED, &manifest);
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "cannot download the builder"),
        }
        session.end_prefetch(&manifest);
    });
}

async fn crawl(session: &Session, manifest: &str) -> Result<Option<usize>> {
    let mut seen = HashSet::from([manifest.to_owned()]);
    let mut wave = vec![manifest.to_owned()];
    while !wave.is_empty() {
        let bodies: Vec<_> = futures_util::stream::iter(wave)
            .map(|name| async move {
                let path = format!("/assets/{name}");
                let key = Key {
                    host: "",
                    kind: "data",
                    path: &path,
                    query: "",
                };
                let body = match session.cache.get(key)? {
                    Some(cached) => Some(cached.body),
                    None => download(session, &LocalHost::Dashboard, "", &path, "").await?,
                };
                anyhow::Ok((name, body))
            })
            .buffer_unordered(CONCURRENCY)
            .collect()
            .await;
        // A name that only looks like a file is a 404: not a failure.
        if !session.upstream.is_online() {
            return Ok(None);
        }
        wave = Vec::new();
        for result in bodies {
            let (name, Some(body)) = result? else {
                continue;
            };
            if !name.ends_with(".js") && !name.ends_with(".css") {
                continue;
            }
            for captures in FILE.captures_iter(&String::from_utf8_lossy(&body)) {
                let file = captures[1].to_owned();
                if seen.insert(file.clone()) {
                    wave.push(file);
                }
            }
        }
    }
    Ok(Some(seen.len()))
}

/// The images and fonts of a project.
pub fn project_files(session: Arc<Session>, project_id: &str, data: &Value) {
    let paths: Vec<String> = data["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|asset| {
            let folder = if asset["type"] == "image" {
                "image"
            } else {
                "asset"
            };
            Some(format!("/cgi/{folder}/{}", asset["name"].as_str()?))
        })
        .collect();
    if paths.is_empty() || !session.upstream.is_online() || !session.start_prefetch(project_id) {
        return;
    }
    let local = LocalHost::Builder {
        project_id: project_id.to_owned(),
    };
    let project_id = project_id.to_owned();
    tokio::spawn(async move {
        let host = session.upstream.instance.upstream_host(&local);
        futures_util::stream::iter(paths)
            .for_each_concurrent(CONCURRENCY, |path| {
                let (session, local, host) = (&session, &local, &host);
                async move {
                    let key = Key {
                        host,
                        kind: "data",
                        path: &path,
                        query: "",
                    };
                    if matches!(session.cache.get_any_query(key), Ok(Some(_))) {
                        return;
                    }
                    if let Err(error) = download(session, local, host, &path, "format=raw").await {
                        tracing::debug!(%path, %error, "cannot download a project file");
                    }
                }
            })
            .await;
        session.end_prefetch(&project_id);
    });
}
