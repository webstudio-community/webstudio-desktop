#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs::File;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use tauri::menu::{Menu, MenuItem, Submenu};
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_opener::OpenerExt;
use tracing_subscriber::EnvFilter;
use webstudio_relay::{DEFAULT_PORT, Relay};

const PORTS_TO_TRY: u16 = 10;

/// Sites the instance sends people to when they log in. They must stay in the
/// app, because they come back to a page the relay has to receive.
const LOGIN_HOSTS: [&str; 2] = ["accounts.google.com", "github.com"];

static WINDOWS: AtomicUsize = AtomicUsize::new(0);

fn main() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(window) = app.webview_windows().values().next() {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .setup(|app| Ok(setup(app.handle())?))
        .on_menu_event(|app, event| {
            if let Err(error) = on_menu(app, event.id().as_ref()) {
                tracing::error!(%error, "menu action failed");
            }
        })
        .run(tauri::generate_context!());
    if let Err(error) = app {
        tracing::error!(%error, "the app stopped");
    }
}

fn setup(app: &AppHandle) -> Result<()> {
    let data_dir = app.path().app_local_data_dir()?;
    std::fs::create_dir_all(&data_dir)?;
    let log = File::create(data_dir.join("app.log"))?;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "warn,webstudio_relay=info,webstudio_desktop=info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(Mutex::new(log))
        .init();
    let relay = tauri::async_runtime::block_on(async {
        for port in DEFAULT_PORT..DEFAULT_PORT + PORTS_TO_TRY {
            if let Ok(relay) = Relay::start(&data_dir.join("relay"), port).await {
                return Ok(relay);
            }
        }
        Relay::start(&data_dir.join("relay"), 0).await
    })?;
    app.set_menu(menu(app)?)?;
    open_window(app, &relay, relay.start_url().parse()?)?;
    app.manage(relay);
    Ok(())
}

fn menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let is_french = sys_locale::get_locale().is_some_and(|locale| locale.starts_with("fr"));
    let item = |id, english, french| {
        let label = if is_french { french } else { english };
        MenuItem::with_id(app, id, label, true, None::<&str>)
    };
    let submenu = Submenu::with_items(
        app,
        "Webstudio",
        true,
        &[
            &item("dashboard", "All projects", "Tous les projets")?,
            &item(
                "control",
                "Offline projects and server",
                "Projets hors ligne et serveur",
            )?,
            &item("back", "Back", "Page précédente")?,
            &item("reload", "Reload", "Recharger")?,
        ],
    )?;
    Menu::with_items(app, &[&submenu])
}

fn on_menu(app: &AppHandle, id: &str) -> Result<()> {
    let relay = app.state::<Relay>();
    let windows = app.webview_windows();
    let Some(window) = windows
        .values()
        .find(|window| window.is_focused().unwrap_or(false))
        .or_else(|| windows.values().next())
    else {
        return Ok(());
    };
    match id {
        "dashboard" => window.navigate(relay.start_url().parse()?)?,
        "control" => window.navigate(relay.control_url().parse()?)?,
        "back" => window.eval("history.back()")?,
        "reload" => window.reload()?,
        _ => {}
    }
    Ok(())
}

fn open_externally(app: &AppHandle, url: &Url) {
    if matches!(url.scheme(), "http" | "https" | "mailto")
        && let Err(error) = app.opener().open_url(url.as_str(), None::<&str>)
    {
        tracing::warn!(%error, "cannot open the browser");
    }
}

fn open_window(app: &AppHandle, relay: &Relay, url: Url) -> Result<WebviewWindow> {
    let label = format!("window-{}", WINDOWS.fetch_add(1, Ordering::Relaxed));
    let navigation = (app.clone(), relay.clone(), label.clone());
    let new_window = (app.clone(), relay.clone());
    let window = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(url))
        .title("Webstudio Desktop")
        .inner_size(1440.0, 900.0)
        .min_inner_size(900.0, 600.0)
        .zoom_hotkeys_enabled(true)
        // On Windows the native handler swallows the builder's drag and drop.
        .disable_drag_drop_handler()
        .on_document_title_changed(|window, title| {
            let _ = window.set_title(&title);
        })
        .on_navigation(move |url| {
            let (app, relay, label) = &navigation;
            if relay.is_local(url.as_str()) || !matches!(url.scheme(), "http" | "https") {
                return true;
            }
            if let Some(local) = relay
                .localize(url.as_str())
                .and_then(|local| local.parse().ok())
            {
                let (app, label) = (app.clone(), label.clone());
                // The webview cannot start a navigation while deciding on one.
                tauri::async_runtime::spawn(async move {
                    if let Some(window) = app.get_webview_window(&label) {
                        let _ = window.navigate(local);
                    }
                });
                return false;
            }
            // Elsewhere than on Windows, embedded frames are reported here too.
            if !cfg!(windows)
                || url
                    .host_str()
                    .is_some_and(|host| LOGIN_HOSTS.contains(&host))
            {
                return true;
            }
            open_externally(app, url);
            false
        })
        .on_new_window(move |url, _| {
            let (app, relay) = new_window.clone();
            let local = match relay.localize(url.as_str()) {
                Some(local) => local.parse().ok(),
                None => relay.is_local(url.as_str()).then(|| url.clone()),
            };
            let Some(local) = local else {
                open_externally(&app, &url);
                return NewWindowResponse::Deny;
            };
            // Creating a window from this handler would block on Windows.
            tauri::async_runtime::spawn(async move {
                if let Err(error) = open_window(&app, &relay, local) {
                    tracing::error!(%error, "cannot open a window");
                }
            });
            NewWindowResponse::Deny
        })
        .build()?;
    Ok(window)
}
