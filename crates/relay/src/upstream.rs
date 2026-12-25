//! Requests to the instance, with the stored session.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use reqwest::Body;
use serde_json::{Value, json};

use crate::cookies;
use crate::hosts::{Instance, LocalHost};
use crate::store::Store;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LOGIN_REDIRECTS: usize = 10;
const CLIENT_VERSION: &str = "clientVersion";
const FORCED_OFFLINE: &str = "forcedOffline";

pub struct Upstream {
    pub instance: Instance,
    client: reqwest::Client,
    reachable: AtomicBool,
    forced_offline: AtomicBool,
}

#[derive(Debug)]
pub enum CallError {
    /// No usable answer: the change may or may not have been received.
    Unreachable,
    /// The instance answered with this tRPC item (`{"error": …}`).
    Refused {
        status: StatusCode,
        item: Value,
    },
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for CallError {
    fn from(error: E) -> Self {
        Self::Internal(error.into())
    }
}

fn is_gateway_error(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
    )
}

/// The builder only serves its pages to what looks like a browser tab.
pub fn navigation_headers() -> HeaderMap {
    HeaderMap::from_iter(
        [
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
            ("sec-fetch-site", "none"),
        ]
        .map(|(name, value)| {
            (
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            )
        }),
    )
}

impl Upstream {
    pub fn new(instance: Instance, store: &Store) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .tcp_keepalive(Duration::from_secs(30));
        // `*.localhost` is only guaranteed to resolve inside browsers.
        if instance.host.split(':').next() == Some("localhost") {
            builder = builder
                .dns_resolver(std::sync::Arc::new(Loopback))
                .no_proxy();
        }
        Ok(Self {
            instance,
            client: builder.build()?,
            reachable: AtomicBool::new(true),
            forced_offline: AtomicBool::new(store.meta(FORCED_OFFLINE)?.as_deref() == Some("1")),
        })
    }

    pub fn is_online(&self) -> bool {
        self.reachable.load(Ordering::Relaxed) && !self.is_forced_offline()
    }

    pub fn is_forced_offline(&self) -> bool {
        self.forced_offline.load(Ordering::Relaxed)
    }

    pub fn force_offline(&self, store: &Store, offline: bool) -> Result<()> {
        store.set_meta(FORCED_OFFLINE, if offline { "1" } else { "0" })?;
        self.forced_offline.store(offline, Ordering::Relaxed);
        Ok(())
    }

    fn mark(&self, reachable: bool) {
        if self.reachable.swap(reachable, Ordering::Relaxed) != reachable {
            tracing::info!(reachable, "instance");
        }
    }

    /// Sends a request; `None` means the instance cannot be reached.
    #[expect(clippy::too_many_arguments)]
    pub async fn send(
        &self,
        store: &Store,
        method: Method,
        local: &LocalHost,
        path_and_query: &str,
        mut headers: HeaderMap,
        body: Option<Body>,
        timeout: Option<Duration>,
    ) -> Result<Option<reqwest::Response>> {
        if self.is_forced_offline() {
            return Ok(None);
        }
        let host = self.instance.upstream_host(local);
        let browser = headers
            .remove(header::COOKIE)
            .and_then(|value| value.to_str().ok().map(str::to_owned));
        if let Some(cookie) = cookies::header(store, &host, browser.as_deref())? {
            headers.insert(header::COOKIE, HeaderValue::from_str(&cookie)?);
        }
        let url = format!("{}{path_and_query}", self.instance.upstream_origin(local));
        let mut request = self.client.request(method, url).headers(headers);
        if let Some(body) = body {
            request = request.body(body);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        match request.send().await {
            Ok(response) if is_gateway_error(response.status()) => {
                self.mark(false);
                Ok(None)
            }
            Ok(response) => {
                self.mark(true);
                Ok(Some(response))
            }
            Err(error) => {
                tracing::debug!(%error, "request failed");
                // A slow answer to one request does not mean the network is gone.
                if error.is_connect() || !error.is_timeout() {
                    self.mark(false);
                }
                Ok(None)
            }
        }
    }

    /// Checks the connection again; any answer from the builder counts.
    pub async fn probe(&self, store: &Store) -> Result<bool> {
        self.send(
            store,
            Method::GET,
            &LocalHost::Dashboard,
            "/health",
            HeaderMap::new(),
            None,
            Some(Duration::from_secs(5)),
        )
        .await?;
        Ok(self.is_online())
    }

    /// Keeps the cookies of a response, and returns those for the browser.
    pub fn receive_cookies(
        &self,
        store: &Store,
        local: &LocalHost,
        headers: &HeaderMap,
    ) -> Result<Vec<String>> {
        let host = self.instance.upstream_host(local);
        let mut remaining = Vec::new();
        for cookie in headers.get_all(header::SET_COOKIE) {
            let Ok(cookie) = cookie.to_str() else {
                continue;
            };
            remaining.extend(cookies::receive(store, &host, cookie)?);
        }
        Ok(remaining)
    }

    pub fn set_client_version(&self, store: &Store, version: &str) -> Result<()> {
        store.set_meta(CLIENT_VERSION, version)
    }

    pub fn client_version(&self, store: &Store) -> Result<Option<String>> {
        store.meta(CLIENT_VERSION)
    }

    /// Calls one tRPC procedure as the builder page would.
    #[expect(clippy::too_many_arguments)]
    pub async fn call(
        &self,
        store: &Store,
        local: &LocalHost,
        method: Method,
        procedure: &str,
        input: &Value,
        auth_token: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<Value, CallError> {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("content-type", "application/json"),
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-mode", "cors"),
            ("sec-fetch-dest", "empty"),
            ("x-webstudio-client", "browser"),
        ] {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        let host = self.instance.upstream_host(local);
        for (name, value) in [
            ("x-csrf-token", cookies::csrf_token(store, &host)?),
            ("x-webstudio-client-version", self.client_version(store)?),
            ("x-auth-token", auth_token.map(str::to_owned)),
        ] {
            if let Some(value) = value {
                headers.insert(
                    HeaderName::from_static(name),
                    HeaderValue::from_str(&value)?,
                );
            }
        }
        let batch = json!({ "0": input }).to_string();
        let (path, body) = if method == Method::GET {
            let input =
                percent_encoding::utf8_percent_encode(&batch, percent_encoding::NON_ALPHANUMERIC);
            (format!("/trpc/{procedure}?batch=1&input={input}"), None)
        } else {
            (
                format!("/trpc/{procedure}?batch=1"),
                Some(Body::from(batch)),
            )
        };
        let response = self
            .send(
                store,
                method,
                local,
                &path,
                headers,
                body,
                Some(timeout.unwrap_or(CALL_TIMEOUT)),
            )
            .await?
            .ok_or(CallError::Unreachable)?;
        self.receive_cookies(store, local, response.headers())?;
        let status = response.status();
        let body = response.bytes().await.map_err(|_| CallError::Unreachable)?;
        let item = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|mut body| body.get_mut(0).map(Value::take));
        match item {
            Some(mut item) if item["result"].is_object() => Ok(item["result"]["data"].take()),
            Some(item) => Err(CallError::Refused { status, item }),
            // The CSRF and session checks answer with plain text.
            None if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
                Err(CallError::Refused {
                    status,
                    item: Value::Null,
                })
            }
            // A proxy answered in place of the builder.
            None => Err(CallError::Unreachable),
        }
    }

    /// Opens the project page like a browser would: the instance renews the
    /// builder session as long as the dashboard session is valid.
    pub async fn renew_session(&self, store: &Store, project_id: &str) -> Result<bool> {
        let mut local = LocalHost::Builder {
            project_id: project_id.to_owned(),
        };
        let mut path = "/".to_owned();
        for _ in 0..MAX_LOGIN_REDIRECTS {
            let response = self
                .send(
                    store,
                    Method::GET,
                    &local,
                    &path,
                    navigation_headers(),
                    None,
                    Some(CALL_TIMEOUT),
                )
                .await?;
            let Some(response) = response else {
                return Ok(false);
            };
            self.receive_cookies(store, &local, response.headers())?;
            if !response.status().is_redirection() {
                return Ok(response.status().is_success() && !path.starts_with("/login"));
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .context("redirect without location")?
                .to_str()?;
            // Reuse the local form of the address: it names the host to call.
            let target = if location.starts_with('/') {
                path = location.to_owned();
                continue;
            } else {
                match self.instance.localize_url(location, 1) {
                    Some(target) => url::Url::parse(&target)?,
                    None => return Ok(false),
                }
            };
            let host = format!("{}:1", target.host_str().unwrap_or_default());
            let Some(next) = crate::hosts::parse_local_host(&host, 1) else {
                return Ok(false);
            };
            local = next;
            path = target[url::Position::BeforePath..url::Position::AfterQuery].to_owned();
        }
        Ok(false)
    }
}

struct Loopback;

impl reqwest::dns::Resolve for Loopback {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async {
            let address = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
            Ok(Box::new(std::iter::once(address)) as reqwest::dns::Addrs)
        })
    }
}
