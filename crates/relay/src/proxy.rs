//! Serves the instance's builder on localhost, from the network or the cache.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::future::join_all;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

use crate::Session;
use crate::cache::{Cached, Key};
use crate::hosts::LocalHost;
use crate::prefetch;
use crate::store::Status;
use crate::sync::Loaded;
use crate::upstream::CallError;

const MAX_TRPC_BODY: usize = 128 * 1024 * 1024;
const MAX_CACHED_BODY: u64 = 64 * 1024 * 1024;
const CACHED_PAGE_TIMEOUT: Duration = Duration::from_secs(15);
const OFFLINE_MESSAGE: &str =
    "You are offline: this needs a connection to your Webstudio instance.";
const UNSENT_MESSAGE: &str =
    "Some changes have not reached the server yet. Try again once they are sent.";

/// Connection-level headers, and those rewritten for the browser.
const DROPPED_RESPONSE_HEADERS: [HeaderName; 7] = [
    header::CONNECTION,
    header::TRANSFER_ENCODING,
    header::CONTENT_LENGTH,
    header::SET_COOKIE,
    header::STRICT_TRANSPORT_SECURITY,
    header::ALT_SVC,
    HeaderName::from_static("keep-alive"),
];

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// The relay adds the session itself, so `SameSite` cookies no longer protect
/// the instance: other sites may only open pages.
pub fn is_allowed(method: &Method, headers: &HeaderMap) -> bool {
    match header_text(headers, "sec-fetch-site") {
        Some("same-origin") => true,
        _ if *method != Method::GET && *method != Method::HEAD => false,
        Some("none") | None => true,
        Some(_) => {
            header_text(headers, "sec-fetch-mode") == Some("navigate")
                && header_text(headers, "sec-fetch-dest") == Some("document")
        }
    }
}

struct Target<'a> {
    kind: &'a str,
    path: String,
    query: &'a str,
}

impl<'a> Target<'a> {
    fn new(uri: &'a axum::http::Uri, headers: &HeaderMap) -> Self {
        let kind = match header_text(headers, "sec-fetch-dest") {
            Some("document") => "document",
            Some("iframe") => "iframe",
            _ => "data",
        };
        Self {
            kind,
            path: percent_decode_str(uri.path())
                .decode_utf8_lossy()
                .into_owned(),
            query: uri.query().unwrap_or_default(),
        }
    }

    fn is_static(&self) -> bool {
        self.path.starts_with("/assets/")
    }

    fn is_cacheable(&self) -> bool {
        ![
            "/auth",
            "/oauth",
            "/login",
            "/health",
            "/builder-logout",
            "/dashboard-logout",
        ]
        .iter()
        .any(|prefix| self.path.starts_with(prefix))
    }

    fn key(&'a self, host: &'a str) -> Key<'a> {
        Key {
            // The builder's own files are the same for every project.
            host: if self.is_static() { "" } else { host },
            kind: if self.is_static() { "data" } else { self.kind },
            path: &self.path,
            query: self.query,
        }
    }
}

fn from_cache(cached: Cached) -> Response {
    let mut response = Response::new(Body::from(cached.body));
    for (name, value) in cached.headers {
        if let (Ok(name), Ok(value)) = (name.parse::<HeaderName>(), HeaderValue::from_str(&value)) {
            response.headers_mut().append(name, value);
        }
    }
    response
}

fn offline_page() -> Response {
    let headers = [(header::CONTENT_TYPE, "text/html; charset=utf-8")];
    (
        StatusCode::SERVICE_UNAVAILABLE,
        headers,
        include_str!("ui/offline.html"),
    )
        .into_response()
}

fn offline_answer(kind: &str) -> Response {
    match kind {
        "document" | "iframe" => offline_page(),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"message": OFFLINE_MESSAGE})),
        )
            .into_response(),
    }
}

fn trpc_error(procedure: &str, message: &str) -> Value {
    json!({"error": {
        "message": message,
        "code": -32603,
        "data": {"code": "INTERNAL_SERVER_ERROR", "httpStatus": 503, "path": procedure},
    }})
}

fn trpc_response(batch: bool, mut items: Vec<Value>, status: StatusCode) -> Response {
    let body = if batch {
        Value::Array(items)
    } else {
        items.pop().unwrap_or(Value::Null)
    };
    (status, axum::Json(body)).into_response()
}

pub async fn handle(
    session: Arc<Session>,
    port: u16,
    local: LocalHost,
    request: Request,
) -> Result<Response> {
    let path = request.uri().path();
    if let Some(procedures) = path.strip_prefix("/trpc/") {
        let procedures = procedures.split(',').map(str::to_owned).collect();
        return trpc(session, port, local, procedures, request).await;
    }
    if let LocalHost::Builder { project_id } = &local
        && header_text(request.headers(), "sec-fetch-dest") == Some("document")
        && matches!(
            session.engine.store.project_status(project_id)?,
            Status::Conflict | Status::Refused
        )
    {
        let location = format!("http://localhost:{port}/_relay/?project={project_id}");
        return Ok((StatusCode::FOUND, [(header::LOCATION, location)]).into_response());
    }
    let (parts, body) = request.into_parts();
    let body = match parts.method {
        Method::GET | Method::HEAD => None,
        _ => Some(reqwest::Body::wrap_stream(body.into_data_stream())),
    };
    forward(session, port, local, parts, body).await
}

fn request_headers(session: &Session, port: u16, headers: &HeaderMap) -> HeaderMap {
    let mut headers = headers.clone();
    for name in [
        header::HOST,
        header::CONNECTION,
        // The HTTP client negotiates and decodes the compression itself.
        header::ACCEPT_ENCODING,
        // A cached copy needs the full answer, not a 304.
        header::IF_NONE_MATCH,
        header::IF_MODIFIED_SINCE,
    ] {
        headers.remove(name);
    }
    for name in [header::ORIGIN, header::REFERER] {
        if let Some(value) = headers.get(&name).and_then(|value| value.to_str().ok())
            && let Ok(value) =
                HeaderValue::from_str(&session.upstream.instance.delocalize(value, port))
        {
            headers.insert(name, value);
        }
    }
    headers
}

async fn forward(
    session: Arc<Session>,
    port: u16,
    local: LocalHost,
    parts: axum::http::request::Parts,
    body: Option<reqwest::Body>,
) -> Result<Response> {
    let upstream = &session.upstream;
    let host = upstream.instance.upstream_host(&local);
    let target = Target::new(&parts.uri, &parts.headers);
    let cacheable = parts.method == Method::GET
        && !parts.headers.contains_key(header::RANGE)
        && target.is_cacheable();

    if cacheable
        && target.is_static()
        && let Some(cached) = session.cache.get(target.key(&host))?
    {
        return Ok(from_cache(cached));
    }

    let has_copy =
        cacheable && target.kind != "data" && session.cache.contains(target.key(&host))?;
    let response = if upstream.is_online() {
        upstream
            .send(
                &session.store,
                parts.method.clone(),
                &local,
                parts.uri.path_and_query().map_or("/", |path| path.as_str()),
                request_headers(&session, port, &parts.headers),
                body,
                has_copy.then_some(CACHED_PAGE_TIMEOUT),
            )
            .await?
    } else {
        None
    };
    let Some(response) = response else {
        // Offline, the control page is the list of projects that do open.
        if local == LocalHost::Dashboard && target.kind == "document" {
            let location = format!("http://localhost:{port}/_relay/");
            return Ok((StatusCode::FOUND, [(header::LOCATION, location)]).into_response());
        }
        return Ok(match find_copy(&session, &host, &target)? {
            Some(cached) if cacheable => from_cache(cached),
            _ => offline_answer(target.kind),
        });
    };

    let status = response.status();
    let cookies = upstream.receive_cookies(&session.store, &local, response.headers())?;
    let is_html = header_text(response.headers(), "content-type")
        .is_some_and(|content_type| content_type.starts_with("text/html"));
    // Remix serves the data of a page at the page's address.
    let has_origins = is_html || target.query.contains("_data=");

    let mut headers = Vec::new();
    for (name, value) in response.headers() {
        if DROPPED_RESPONSE_HEADERS.contains(name) {
            continue;
        }
        let Ok(value) = value.to_str() else { continue };
        let value = match *name {
            header::LOCATION
            | header::CONTENT_SECURITY_POLICY
            | header::ACCESS_CONTROL_ALLOW_ORIGIN => upstream.instance.localize(value, port),
            _ => value.to_owned(),
        };
        headers.push((name.to_string(), value));
    }

    // Without a full page load, the dashboard stays blank after a password login.
    if target.path.starts_with("/auth/") && response.headers().contains_key("x-remix-redirect") {
        headers.push(("x-remix-reload-document".to_owned(), "true".to_owned()));
    }

    if parts.method == Method::POST && target.path == "/dashboard-logout" && status.is_success() {
        session.cache.clear_private()?;
    }

    let store_copy = cacheable
        && status == StatusCode::OK
        && response
            .content_length()
            .is_none_or(|length| length <= MAX_CACHED_BODY);
    let body = if store_copy || has_origins {
        let Ok(bytes) = response.bytes().await else {
            return Ok(match find_copy(&session, &host, &target)? {
                Some(cached) if cacheable => from_cache(cached),
                _ => offline_answer(target.kind),
            });
        };
        let bytes = if has_origins {
            Bytes::from(
                upstream
                    .instance
                    .localize(&String::from_utf8_lossy(&bytes), port),
            )
        } else {
            bytes
        };
        if store_copy {
            session.cache.put(target.key(&host), &headers, &bytes)?;
            if is_html {
                prefetch::builder(session.clone(), &bytes);
            }
        }
        Body::from(bytes)
    } else {
        Body::from_stream(response.bytes_stream())
    };

    let mut result = Response::new(body);
    *result.status_mut() = status;
    for (name, value) in headers {
        result
            .headers_mut()
            .append(name.parse::<HeaderName>()?, HeaderValue::from_str(&value)?);
    }
    for cookie in cookies {
        result
            .headers_mut()
            .append(header::SET_COOKIE, HeaderValue::from_str(&cookie)?);
    }
    Ok(result)
}

/// The best offline copy: the same address, or for pages and images the same
/// address with other parameters (selected page, requested width…).
fn find_copy(session: &Session, host: &str, target: &Target) -> Result<Option<Cached>> {
    let key = target.key(host);
    if let Some(cached) = session.cache.get(key)? {
        return Ok(Some(cached));
    }
    let is_file = target.path.starts_with("/cgi/");
    if target.kind == "data" && !is_file {
        return Ok(None);
    }
    if let Some(cached) = session.cache.get_any_query(key)? {
        return Ok(Some(cached));
    }
    if let Some(name) = target.path.strip_prefix("/cgi/image/") {
        let path = format!("/cgi/asset/{name}");
        return session.cache.get_any_query(Key { path: &path, ..key });
    }
    Ok(None)
}

async fn trpc(
    session: Arc<Session>,
    port: u16,
    local: LocalHost,
    procedures: Vec<String>,
    request: Request,
) -> Result<Response> {
    let is_query = request.method() == Method::GET;
    let (parts, body) = request.into_parts();
    let parameters: Vec<(String, String)> =
        url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let parameter = |name: &str| {
        parameters
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let batch = parameter("batch") == Some("1");
    let body = if is_query {
        Bytes::new()
    } else {
        axum::body::to_bytes(body, MAX_TRPC_BODY)
            .await
            .context("request too large")?
    };
    let raw_input = if is_query {
        parameter("input").unwrap_or("{}").as_bytes()
    } else {
        &body[..]
    };
    let input: Value = serde_json::from_slice(raw_input).unwrap_or(Value::Null);
    let inputs: Vec<Value> = if batch {
        (0..procedures.len())
            .map(|index| input[index.to_string()].clone())
            .collect()
    } else {
        vec![input]
    };
    let auth_token = header_text(&parts.headers, "x-auth-token").map(str::to_owned);

    if is_query {
        if procedures
            .iter()
            .any(|procedure| procedure == "build.loadData")
        {
            if session.upstream.is_online()
                && let Some(version) = header_text(&parts.headers, "x-webstudio-client-version")
            {
                session
                    .upstream
                    .set_client_version(&session.store, version)?;
            }
            let answers = join_all(procedures.iter().zip(&inputs).map(|(procedure, input)| {
                query(&session, &local, procedure, input, auth_token.as_deref())
            }))
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
            let status = match &answers[..] {
                [(status, _)] => *status,
                _ => StatusCode::OK,
            };
            return Ok(trpc_response(
                batch,
                answers.into_iter().map(|(_, item)| item).collect(),
                status,
            ));
        }
        return forward_queries(session, port, local, parts, batch, procedures, inputs).await;
    }

    if procedures
        .iter()
        .any(|procedure| procedure == "build.patch")
    {
        let mut items = Vec::new();
        for (procedure, input) in procedures.iter().zip(&inputs) {
            if procedure == "build.patch" {
                let answer = session
                    .engine
                    .patch(input.clone(), auth_token.as_deref())
                    .await?;
                items.push(json!({"result": {"data": answer}}));
                continue;
            }
            let answer = session
                .upstream
                .call(
                    &session.store,
                    &local,
                    Method::POST,
                    procedure,
                    input,
                    auth_token.as_deref(),
                    None,
                )
                .await;
            items.push(to_item(procedure, answer)?.1);
        }
        return Ok(trpc_response(batch, items, StatusCode::OK));
    }

    // Publishing, cloning or restoring must see the latest changes.
    for (procedure, input) in procedures.iter().zip(&inputs) {
        let Some(project_id) = input["projectId"].as_str() else {
            continue;
        };
        if !session.engine.flush(project_id).await? {
            let items = procedures
                .iter()
                .map(|procedure| trpc_error(procedure, UNSENT_MESSAGE))
                .collect();
            return Ok(trpc_response(batch, items, StatusCode::SERVICE_UNAVAILABLE));
        }
        if procedure == "domain.publish" && input["destination"] != "static" {
            session.store.set_last_publish(project_id, input)?;
        }
    }
    if !session.upstream.is_online() {
        let items = procedures
            .iter()
            .map(|procedure| trpc_error(procedure, OFFLINE_MESSAGE))
            .collect();
        return Ok(trpc_response(batch, items, StatusCode::SERVICE_UNAVAILABLE));
    }
    forward(session, port, local, parts, Some(body.into())).await
}

fn to_item(procedure: &str, answer: Result<Value, CallError>) -> Result<(StatusCode, Value)> {
    Ok(match answer {
        Ok(data) => (StatusCode::OK, json!({"result": {"data": data}})),
        Err(CallError::Unreachable) => (
            StatusCode::SERVICE_UNAVAILABLE,
            trpc_error(procedure, OFFLINE_MESSAGE),
        ),
        Err(CallError::Refused { status, item }) if item.is_null() => (
            status,
            trpc_error(procedure, "Log in again, then reload the page."),
        ),
        Err(CallError::Refused { status, item }) => (status, item),
        Err(CallError::Internal(error)) => return Err(error),
    })
}

async fn query(
    session: &Arc<Session>,
    local: &LocalHost,
    procedure: &str,
    input: &Value,
    auth_token: Option<&str>,
) -> Result<(StatusCode, Value)> {
    if procedure == "build.loadData"
        && let Some(project_id) = input["projectId"].as_str()
    {
        let answer = match session.engine.load(project_id, auth_token).await? {
            Loaded::Data(data) => {
                prefetch::project_files(session.clone(), project_id, &data);
                Ok(data)
            }
            Loaded::Refused { status, item } => Err(CallError::Refused { status, item }),
            Loaded::Unavailable => Err(CallError::Unreachable),
        };
        return to_item(procedure, answer);
    }
    let host = session.upstream.instance.upstream_host(local);
    let input_text = input.to_string();
    let key = Key {
        host: &host,
        kind: "trpc",
        path: procedure,
        query: &input_text,
    };
    let answer = session
        .upstream
        .call(
            &session.store,
            local,
            Method::GET,
            procedure,
            input,
            auth_token,
            None,
        )
        .await;
    match answer {
        Err(CallError::Unreachable) => cached_item(session, key, procedure),
        answer => {
            let item = to_item(procedure, answer)?;
            if item.0 == StatusCode::OK {
                session.cache.put(key, &[], item.1.to_string().as_bytes())?;
            }
            Ok(item)
        }
    }
}

fn cached_item(session: &Session, key: Key, procedure: &str) -> Result<(StatusCode, Value)> {
    Ok(match session.cache.get(key)? {
        Some(cached) => (StatusCode::OK, serde_json::from_slice(&cached.body)?),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            trpc_error(procedure, OFFLINE_MESSAGE),
        ),
    })
}

/// The builder groups queries differently from one time to the next, so each
/// answer is kept on its own.
async fn forward_queries(
    session: Arc<Session>,
    port: u16,
    local: LocalHost,
    parts: axum::http::request::Parts,
    batch: bool,
    procedures: Vec<String>,
    inputs: Vec<Value>,
) -> Result<Response> {
    let host = session.upstream.instance.upstream_host(&local);
    let texts: Vec<String> = inputs.iter().map(Value::to_string).collect();
    let keys = || {
        procedures.iter().zip(&texts).map(|(procedure, text)| Key {
            host: &host,
            kind: "trpc",
            path: procedure,
            query: text,
        })
    };
    if session.upstream.is_online() {
        let headers = request_headers(&session, port, &parts.headers);
        let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
        let response = session
            .upstream
            .send(
                &session.store,
                Method::GET,
                &local,
                path,
                headers,
                None,
                None,
            )
            .await?;
        if let Some(response) = response {
            let status = response.status();
            session
                .upstream
                .receive_cookies(&session.store, &local, response.headers())?;
            let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
            let body = response.bytes().await?;
            if let Ok(answer) = serde_json::from_slice::<Value>(&body) {
                let items = match &answer {
                    Value::Array(items) if batch => &items[..],
                    answer => std::slice::from_ref(answer),
                };
                for (key, item) in keys().zip(items) {
                    if item["result"].is_object() {
                        session.cache.put(key, &[], item.to_string().as_bytes())?;
                    }
                }
            }
            let mut result = (status, body).into_response();
            if let Some(content_type) = content_type {
                result
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, content_type);
            }
            return Ok(result);
        }
    }
    let items = keys()
        .zip(&procedures)
        .map(|(key, procedure)| Ok(cached_item(&session, key, procedure)?.1))
        .collect::<Result<Vec<_>>>()?;
    Ok(trpc_response(batch, items, StatusCode::OK))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(method: Method, site: &'static str, mode: &'static str, dest: &'static str) -> bool {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("sec-fetch-site", site),
            ("sec-fetch-mode", mode),
            ("sec-fetch-dest", dest),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        is_allowed(&method, &headers)
    }

    #[test]
    fn other_sites_can_only_open_pages() {
        assert!(allowed(Method::POST, "same-origin", "cors", "empty"));
        assert!(allowed(Method::GET, "cross-site", "navigate", "document"));
        assert!(allowed(Method::GET, "none", "navigate", "document"));
        assert!(!allowed(Method::POST, "cross-site", "navigate", "document"));
        assert!(!allowed(Method::GET, "cross-site", "no-cors", "image"));
        assert!(!allowed(Method::GET, "same-site", "cors", "empty"));
        assert!(!allowed(Method::GET, "cross-site", "navigate", "iframe"));
        assert!(!is_allowed(&Method::POST, &HeaderMap::new()));
    }
}
