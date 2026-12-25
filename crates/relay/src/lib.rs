//! Local-first relay between the Webstudio builder and a self-hosted instance.

mod cache;
mod control;
mod cookies;
mod hosts;
mod patch;
mod prefetch;
mod proxy;
mod store;
mod sync;
mod upstream;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::net::TcpListener;

use cache::Cache;
use hosts::{Instance, LocalHost};
use store::Store;
use sync::Engine;
use upstream::Upstream;

/// Fixed, because browsers tie the builder's local settings to the address.
pub const DEFAULT_PORT: u16 = 47821;

const TICK: Duration = Duration::from_secs(5);
const TICKS_BETWEEN_RETRIES: u64 = 12;

/// Everything about one instance. Each has its own folder: switching to
/// another instance never mixes projects or sessions.
struct Session {
    store: Arc<Store>,
    cache: Cache,
    upstream: Arc<Upstream>,
    engine: Engine,
    prefetching: Mutex<HashSet<String>>,
}

impl Session {
    fn open(data_dir: &Path, instance: Instance) -> Result<Self> {
        let directory = data_dir
            .join("instances")
            .join(instance.host.replace(':', "_"));
        std::fs::create_dir_all(&directory)?;
        let store = Arc::new(Store::open(&directory.join("state.db"))?);
        let upstream = Arc::new(Upstream::new(instance, &store)?);
        Ok(Self {
            cache: Cache::open(&directory.join("cache.db"))?,
            engine: Engine::new(store.clone(), upstream.clone()),
            store,
            upstream,
            prefetching: Mutex::default(),
        })
    }

    fn start_prefetch(&self, name: &str) -> bool {
        self.prefetching
            .lock()
            .is_ok_and(|mut names| names.insert(name.to_owned()))
    }

    fn end_prefetch(&self, name: &str) {
        if let Ok(mut names) = self.prefetching.lock() {
            names.remove(name);
        }
    }
}

struct App {
    data_dir: PathBuf,
    port: u16,
    session: RwLock<Option<Arc<Session>>>,
}

impl App {
    fn session(&self) -> Option<Arc<Session>> {
        self.session.read().ok()?.clone()
    }

    fn instance_file(&self) -> PathBuf {
        self.data_dir.join("instance.txt")
    }

    fn connect(&self, instance: Instance) -> Result<()> {
        let session = Session::open(&self.data_dir, instance.clone())?;
        std::fs::write(self.instance_file(), instance.origin())?;
        if let Ok(mut current) = self.session.write() {
            *current = Some(Arc::new(session));
        }
        Ok(())
    }
}

/// A running relay.
#[derive(Clone)]
pub struct Relay {
    app: Arc<App>,
}

impl Relay {
    /// Starts serving in the background of the current Tokio runtime.
    pub async fn start(data_dir: &Path, port: u16) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("port {port} is already in use"))?;
        let app = Arc::new(App {
            data_dir: data_dir.to_owned(),
            port: listener.local_addr()?.port(),
            session: RwLock::default(),
        });
        if let Ok(origin) = std::fs::read_to_string(app.instance_file()) {
            app.connect(Instance::parse(&origin)?)?;
        }
        tokio::spawn(keep_in_sync(app.clone()));
        let router = Router::new().fallback(serve).with_state(app.clone());
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::error!(%error, "the relay stopped");
            }
        });
        Ok(Self { app })
    }

    /// Every project of the instance, or the choice of an instance.
    pub fn start_url(&self) -> String {
        match self.app.session() {
            Some(_) => format!("http://localhost:{}/dashboard", self.app.port),
            None => self.control_url(),
        }
    }

    /// The projects available offline and the connection settings.
    pub fn control_url(&self) -> String {
        format!("http://localhost:{}/_relay/", self.app.port)
    }

    /// The local twin of an instance address, or `None` for any other site.
    pub fn localize(&self, url: &str) -> Option<String> {
        self.app
            .session()?
            .upstream
            .instance
            .localize_url(url, self.app.port)
    }

    pub fn is_local(&self, url: &str) -> bool {
        url::Url::parse(url).is_ok_and(|url| {
            let host = format!(
                "{}:{}",
                url.host_str().unwrap_or_default(),
                url.port().unwrap_or(80)
            );
            url.scheme() == "http" && hosts::parse_local_host(&host, self.app.port).is_some()
        })
    }
}

async fn keep_in_sync(app: Arc<App>) {
    let mut ticks: u64 = 0;
    loop {
        tokio::time::sleep(TICK).await;
        ticks += 1;
        let Some(session) = app.session() else {
            continue;
        };
        if session.upstream.is_forced_offline() {
            continue;
        }
        let was_online = session.upstream.is_online();
        let retry = ticks.is_multiple_of(TICKS_BETWEEN_RETRIES);
        if (!was_online || retry)
            && !matches!(session.upstream.probe(&session.store).await, Ok(true))
        {
            continue;
        }
        if let Err(error) = session.engine.flush_all(!was_online || retry).await {
            tracing::warn!(%error, "cannot synchronize");
        }
    }
}

async fn serve(State(app): State<Arc<App>>, request: Request) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(|host| hosts::parse_local_host(host, app.port));
    let Some(local) = host else {
        return (StatusCode::MISDIRECTED_REQUEST, "Unknown host").into_response();
    };
    if !proxy::is_allowed(request.method(), request.headers()) {
        return (StatusCode::FORBIDDEN, "Cross-site request refused").into_response();
    }
    let (method, uri) = (request.method().clone(), request.uri().clone());
    let result = if local == LocalHost::Dashboard && request.uri().path().starts_with("/_relay") {
        control::handle(app, request).await
    } else if let Some(session) = app.session() {
        proxy::handle(session, app.port, local, request).await
    } else {
        let location = format!("http://localhost:{}/_relay/", app.port);
        Ok((StatusCode::FOUND, [(header::LOCATION, location)]).into_response())
    };
    let response = result.unwrap_or_else(|error| {
        tracing::error!(error = format!("{error:#}"), "request failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "The local relay failed. See its log.",
        )
            .into_response()
    });
    tracing::debug!(%method, path = uri.path(), status = response.status().as_u16(), "answered");
    response
}
