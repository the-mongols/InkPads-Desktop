mod auth;
mod replay;
mod uploader;
mod watcher;
mod wows;

use auth::{
    clear_session_token, format_account_label, load_session_token, save_session_token,
    start_loopback_login,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, State, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_updater::UpdaterExt;
use tokio::sync::{mpsc, RwLock};
use watcher::WatcherStatus;
use wows::{load_config, normalize_replays_dir, resolve_replays_dir, save_config, AppConfig};

const RELEASES_LATEST_API: &str =
    "https://api.github.com/repos/the-mongols/InkPads-Desktop/releases/latest";
const RELEASES_LATEST_PAGE: &str =
    "https://github.com/the-mongols/InkPads-Desktop/releases/latest";

#[derive(Debug, Clone, Serialize)]
pub struct UpdateStatus {
    pub current_version: String,
    pub available_version: Option<String>,
    pub has_update: bool,
    pub can_auto_install: bool,
    pub release_url: String,
    pub notes: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    body: Option<String>,
    draft: Option<bool>,
    prerelease: Option<bool>,
}

struct TrayHandles {
    tray: TrayIcon,
    status_item: MenuItem<tauri::Wry>,
    account_item: MenuItem<tauri::Wry>,
    last_event_item: MenuItem<tauri::Wry>,
    toggle_item: MenuItem<tauri::Wry>,
}

struct AppState {
    status: Arc<RwLock<WatcherStatus>>,
    config: Arc<RwLock<AppConfig>>,
    token: Arc<RwLock<Option<String>>>,
    dir_tx: mpsc::Sender<Option<PathBuf>>,
    requeue_tx: mpsc::Sender<()>,
    tray_handles: RwLock<Option<TrayHandles>>,
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches('v').split('-').next()?;
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    Some((major, minor, patch))
}

fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

fn truncate_menu_text(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        text.to_string()
    } else {
        let head: String = chars.into_iter().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

pub async fn refresh_tray_ui(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let st = state.status.read().await.clone();
    let guard = state.tray_handles.read().await;
    if let Some(handles) = guard.as_ref() {
        let _ = handles.status_item.set_text(format!("Watcher: {}", st.state));
        let acct = st.linked_account.as_deref().unwrap_or("Not Linked");
        let _ = handles.account_item.set_text(format!("Account: {acct}"));
        let last_label = st
            .last_event
            .as_deref()
            .map(|e| format!("Last: {}", truncate_menu_text(e, 48)))
            .unwrap_or_else(|| "Last: Ready".to_string());
        let _ = handles.last_event_item.set_text(last_label);
        let _ = handles.toggle_item.set_text(if st.paused {
            "Resume Watcher"
        } else {
            "Pause Watcher"
        });
        let tooltip = format!("InkPads — {} ({acct})", st.state);
        let _ = handles.tray.set_tooltip(Some(tooltip));
    }
}

#[tauri::command]
async fn get_watcher_status(state: State<'_, AppState>) -> Result<WatcherStatus, String> {
    Ok(state.status.read().await.clone())
}

#[tauri::command]
fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
async fn toggle_watcher(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<WatcherStatus, String> {
    let paused = {
        let mut cfg = state.config.write().await;
        cfg.paused = !cfg.paused;
        let _ = save_config(&cfg);
        cfg.paused
    };
    let snapshot = {
        let mut st = state.status.write().await;
        st.paused = paused;
        if st.replays_dir.is_some() {
            st.state = if paused {
                "Paused".to_string()
            } else {
                "Watching".to_string()
            };
        }
        st.clone()
    };
    if !paused {
        let _ = state.requeue_tx.try_send(());
    }
    let _ = app.emit("inkpads://status-changed", &snapshot);
    refresh_tray_ui(&app).await;
    Ok(snapshot)
}

#[tauri::command]
async fn sync_web_session(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    token: String,
    nickname: Option<String>,
    clan: Option<String>,
) -> Result<WatcherStatus, String> {
    let clean_token = token.trim().to_string();
    if clean_token.is_empty() {
        return Err("Empty session token".to_string());
    }

    let current_tok = state.token.read().await.clone();
    let token_changed = current_tok.as_deref() != Some(clean_token.as_str());

    if token_changed {
        if let Err(e) = save_session_token(&clean_token) {
            tracing::warn!(error = %e, "Failed to store synced token in Windows Credential Manager");
        }
        *state.token.write().await = Some(clean_token);
    }

    {
        let mut cfg = state.config.write().await;
        if let Some(ref nick) = nickname {
            if !nick.trim().is_empty() {
                cfg.linked_nickname = Some(nick.trim().to_string());
            }
        }
        if let Some(ref c) = clan {
            if !c.trim().is_empty() {
                cfg.linked_clan = Some(c.trim().to_string());
            }
        }
        let _ = save_config(&cfg);
    }

    let cfg_snap = state.config.read().await.clone();
    let label = format_account_label(
        cfg_snap.linked_nickname.as_deref(),
        cfg_snap.linked_clan.as_deref(),
    );

    let snapshot = {
        let mut st = state.status.write().await;
        st.linked_account = label.clone();
        if token_changed {
            st.last_event = Some(match label {
                Some(ref l) => format!("Synced WG account: {l}"),
                None => "Synced WG account".to_string(),
            });
        }
        st.clone()
    };

    if token_changed {
        tracing::info!(account = ?snapshot.linked_account, "Synced WebView WG session to desktop watcher");
        let _ = app.emit("inkpads://status-changed", &snapshot);
        refresh_tray_ui(&app).await;
        let _ = state.requeue_tx.try_send(());
    }

    Ok(snapshot)
}

#[tauri::command]
async fn clear_web_session(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<WatcherStatus, String> {
    let had_token = state.token.read().await.is_some();
    if had_token {
        clear_session_token();
        *state.token.write().await = None;
        {
            let mut cfg = state.config.write().await;
            cfg.linked_nickname = None;
            cfg.linked_clan = None;
            let _ = save_config(&cfg);
        }
    }
    let snapshot = {
        let mut st = state.status.write().await;
        st.linked_account = None;
        if had_token {
            st.last_event = Some("Signed out".to_string());
        }
        st.clone()
    };
    if had_token {
        let _ = app.emit("inkpads://status-changed", &snapshot);
        refresh_tray_ui(&app).await;
    }
    Ok(snapshot)
}

#[tauri::command]
fn pick_wows_folder_cmd(app: tauri::AppHandle) {
    pick_wows_folder(app);
}

#[tauri::command]
fn window_minimize(app: tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.minimize();
    }
}

#[tauri::command]
fn window_toggle_maximize(app: tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if win.is_maximized().unwrap_or(false) {
            let _ = win.unmaximize();
        } else {
            let _ = win.maximize();
        }
    }
}

#[tauri::command]
fn window_hide_to_tray(app: tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
}

#[tauri::command]
fn open_external_url(app: tauri::AppHandle, url: String) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("Only HTTPS external URLs are permitted".to_string());
    }
    app.opener()
        .open_url(&url, None::<&str>)
        .map_err(|e| format!("Failed to open URL: {e}"))
}

async fn query_github_latest_release() -> Result<GithubRelease, String> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("InkPads-Desktop/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let res = client
        .get(RELEASES_LATEST_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("GitHub release check failed: {e}"))?;

    if !res.status().is_success() {
        return Err(format!("GitHub API HTTP {}", res.status()));
    }

    res.json::<GithubRelease>()
        .await
        .map_err(|e| format!("Invalid GitHub release JSON: {e}"))
}

async fn check_for_updates_status(app: &tauri::AppHandle) -> UpdateStatus {
    let current_version = env!("CARGO_PKG_VERSION").to_string();

    if let Ok(updater) = app.updater() {
        match updater.check().await {
            Ok(Some(update)) => {
                let ver = update.version.clone();
                return UpdateStatus {
                    current_version,
                    available_version: Some(ver),
                    has_update: true,
                    can_auto_install: true,
                    release_url: RELEASES_LATEST_PAGE.to_string(),
                    notes: update.body.clone(),
                    error: None,
                };
            }
            Ok(None) => {
                return UpdateStatus {
                    current_version,
                    available_version: None,
                    has_update: false,
                    can_auto_install: false,
                    release_url: RELEASES_LATEST_PAGE.to_string(),
                    notes: None,
                    error: None,
                };
            }
            Err(e) => {
                tracing::debug!(error = %e, "Signed updater manifest check skipped; falling back to GitHub releases API");
            }
        }
    }

    match query_github_latest_release().await {
        Ok(rel) => {
            let is_published = !rel.draft.unwrap_or(false) && !rel.prerelease.unwrap_or(false);
            let latest_clean = rel.tag_name.trim_start_matches('v').to_string();
            if is_published && is_newer_version(&current_version, &latest_clean) {
                UpdateStatus {
                    current_version,
                    available_version: Some(latest_clean),
                    has_update: true,
                    can_auto_install: false,
                    release_url: rel.html_url,
                    notes: rel.body,
                    error: None,
                }
            } else {
                UpdateStatus {
                    current_version,
                    available_version: None,
                    has_update: false,
                    can_auto_install: false,
                    release_url: rel.html_url,
                    notes: None,
                    error: None,
                }
            }
        }
        Err(e) => UpdateStatus {
            current_version,
            available_version: None,
            has_update: false,
            can_auto_install: false,
            release_url: RELEASES_LATEST_PAGE.to_string(),
            notes: None,
            error: Some(e),
        },
    }
}

#[tauri::command]
async fn check_for_updates_cmd(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<UpdateStatus, String> {
    let info = check_for_updates_status(&app).await;
    if info.has_update {
        if let Some(ref ver) = info.available_version {
            let snapshot = {
                let mut st = state.status.write().await;
                st.last_event = Some(format!("Update available: v{ver}"));
                st.clone()
            };
            let _ = app.emit("inkpads://status-changed", &snapshot);
            refresh_tray_ui(&app).await;
        }
    }
    Ok(info)
}

#[tauri::command]
async fn install_update_cmd(app: tauri::AppHandle) -> Result<(), String> {
    let updater = app
        .updater()
        .map_err(|e| format!("Updater unavailable: {e}"))?;
    let Some(update) = updater
        .check()
        .await
        .map_err(|e| format!("Update check failed: {e}"))?
    else {
        return Err("No signed update package available".to_string());
    };

    let app_for_progress = app.clone();
    let mut downloaded_total: usize = 0;
    update
        .download_and_install(
            move |chunk_len, content_len| {
                downloaded_total += chunk_len;
                let percent = content_len
                    .filter(|&total| total > 0)
                    .map(|total| (downloaded_total as f64 / total as f64) * 100.0);
                let _ = app_for_progress.emit(
                    "inkpads://update-progress",
                    serde_json::json!({
                        "downloaded": downloaded_total,
                        "total": content_len,
                        "percent": percent,
                    }),
                );
            },
            || {},
        )
        .await
        .map_err(|e| format!("Failed to install update: {e}"))?;

    app.restart();
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}

fn pick_wows_folder(app: tauri::AppHandle) {
    tracing::info!("Opening WoWS folder picker");
    app.dialog().file().pick_folder(move |folder| {
        let Some(folder_path) = folder else {
            tracing::info!("WoWS folder selection cancelled");
            return;
        };
        let Ok(raw_path) = folder_path.into_path() else {
            return;
        };
        let Some(replays_dir) = normalize_replays_dir(&raw_path) else {
            tracing::warn!(path = %raw_path.display(), "Selected folder is not a WoWS root or replays directory");
            let app_clone = app.clone();
            tauri::async_runtime::spawn(async move {
                let state = app_clone.state::<AppState>();
                let snapshot = {
                    let mut st = state.status.write().await;
                    st.last_event = Some("Selected folder is not a WoWS or replays folder".to_string());
                    st.clone()
                };
                let _ = app_clone.emit("inkpads://status-changed", &snapshot);
                refresh_tray_ui(&app_clone).await;
            });
            return;
        };
        tracing::info!(path = %replays_dir.display(), "Updated WoWS replays folder");
        let app_clone = app.clone();
        let state = app.state::<AppState>();
        let dir_tx = state.dir_tx.clone();
        let config = Arc::clone(&state.config);
        tauri::async_runtime::spawn(async move {
            {
                let mut cfg = config.write().await;
                cfg.wows_replays_dir = Some(replays_dir.clone());
                let _ = save_config(&cfg);
            }
            let _ = dir_tx.send(Some(replays_dir)).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            refresh_tray_ui(&app_clone).await;
        });
    });
}

fn trigger_link_account(app: tauri::AppHandle, region: &'static str) {
    tracing::info!(region, "Starting WG account link flow");
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let token_slot = Arc::clone(&state.token);
        let config = Arc::clone(&state.config);
        let status = Arc::clone(&state.status);
        let requeue_tx = state.requeue_tx.clone();
        if let Err(e) =
            start_loopback_login(app.clone(), region, token_slot, config, status.clone(), requeue_tx)
                .await
        {
            tracing::warn!(error = %e, "WG account link failed");
            let snapshot = {
                let mut st = status.write().await;
                st.last_event = Some(format!("Link failed: {e}"));
                st.clone()
            };
            let _ = app.emit("inkpads://status-changed", &snapshot);
            refresh_tray_ui(&app).await;
        }
    });
}

fn check_for_updates_bg(
    app: tauri::AppHandle,
    status: Arc<RwLock<WatcherStatus>>,
    user_initiated: bool,
) {
    tauri::async_runtime::spawn(async move {
        let info = check_for_updates_status(&app).await;
        if info.has_update {
            if let Some(ref version) = info.available_version {
                tracing::info!(%version, can_auto_install = info.can_auto_install, "InkPads Desktop update available");
                let snapshot = {
                    let mut st = status.write().await;
                    st.last_event = Some(format!("Update available: v{version}"));
                    st.clone()
                };
                let _ = app.emit("inkpads://status-changed", &snapshot);
                let _ = app.emit("inkpads://update-available", &info);
                refresh_tray_ui(&app).await;
                if user_initiated {
                    show_main_window(&app);
                    if let Some(win) = app.get_webview_window("main") {
                        let _ = win.eval("window.__inkpadsOpenUpdateModal?.();");
                    }
                }
            }
        } else if user_initiated {
            let msg = match info.error {
                Some(ref err) => format!("Update check failed: {err}"),
                None => "InkPads Desktop is up to date".to_string(),
            };
            let snapshot = {
                let mut st = status.write().await;
                st.last_event = Some(msg);
                st.clone()
            };
            let _ = app.emit("inkpads://status-changed", &snapshot);
            let _ = app.emit("inkpads://update-available", &info);
            refresh_tray_ui(&app).await;
            show_main_window(&app);
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "inkpads_desktop_lib=info".into()),
        )
        .init();

    let cfg = load_config();
    let initial_dir = resolve_replays_dir(&cfg);
    let initial_paused = cfg.paused;
    let initial_token = load_session_token();
    let initial_account = if initial_token.is_some() {
        format_account_label(cfg.linked_nickname.as_deref(), cfg.linked_clan.as_deref())
    } else {
        None
    };

    let initial_state_str = if initial_dir.is_some() {
        if initial_paused {
            "Paused".to_string()
        } else {
            "Watching".to_string()
        }
    } else {
        "WoWS Folder Not Found".to_string()
    };

    let status = Arc::new(RwLock::new(WatcherStatus {
        replays_dir: initial_dir.as_ref().map(|p| p.display().to_string()),
        paused: initial_paused,
        state: initial_state_str.clone(),
        linked_account: initial_account.clone(),
        last_event: None,
    }));
    let config = Arc::new(RwLock::new(cfg));
    let token = Arc::new(RwLock::new(initial_token));
    let (dir_tx, dir_rx) = mpsc::channel::<Option<PathBuf>>(8);
    let (requeue_tx, requeue_rx) = mpsc::channel::<()>(16);

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(AppState {
            status: Arc::clone(&status),
            config: Arc::clone(&config),
            token: Arc::clone(&token),
            dir_tx: dir_tx.clone(),
            requeue_tx: requeue_tx.clone(),
            tray_handles: RwLock::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            get_watcher_status,
            get_app_version,
            toggle_watcher,
            sync_web_session,
            clear_web_session,
            pick_wows_folder_cmd,
            check_for_updates_cmd,
            install_update_cmd,
            open_external_url,
            window_minimize,
            window_toggle_maximize,
            window_hide_to_tray
        ])
        .setup(move |app| {
            watcher::spawn_watcher(
                app.handle().clone(),
                Arc::clone(&status),
                Arc::clone(&token),
                dir_rx,
                requeue_rx,
                initial_dir.clone(),
            );
            check_for_updates_bg(app.handle().clone(), Arc::clone(&status), false);

            let status_item = MenuItem::with_id(
                app,
                "status_label",
                format!("Watcher: {initial_state_str}"),
                false,
                None::<&str>,
            )?;
            let acct_label = initial_account.as_deref().unwrap_or("Not Linked");
            let account_item = MenuItem::with_id(
                app,
                "account_label",
                format!("Account: {acct_label}"),
                false,
                None::<&str>,
            )?;
            let last_event_item = MenuItem::with_id(
                app,
                "last_event_label",
                "Last: Ready",
                false,
                None::<&str>,
            )?;

            let open_item = MenuItem::with_id(app, "open", "Open InkPads", true, None::<&str>)?;
            let toggle_text = if initial_paused {
                "Resume Watcher"
            } else {
                "Pause Watcher"
            };
            let toggle_item =
                MenuItem::with_id(app, "toggle", toggle_text, true, None::<&str>)?;
            let folder_item =
                MenuItem::with_id(app, "folder", "Select WoWS Folder...", true, None::<&str>)?;

            let link_na =
                MenuItem::with_id(app, "link_com", "North America (NA)", true, None::<&str>)?;
            let link_eu = MenuItem::with_id(app, "link_eu", "Europe (EU)", true, None::<&str>)?;
            let link_asia =
                MenuItem::with_id(app, "link_asia", "Asia (ASIA)", true, None::<&str>)?;
            let link_submenu =
                Submenu::with_items(app, "Link WG Account", true, &[&link_na, &link_eu, &link_asia])?;
            let unlink_item =
                MenuItem::with_id(app, "unlink", "Sign Out", true, None::<&str>)?;
            let update_item =
                MenuItem::with_id(app, "update", "Check for Updates", true, None::<&str>)?;

            let sep1 = PredefinedMenuItem::separator(app)?;
            let sep2 = PredefinedMenuItem::separator(app)?;
            let sep3 = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit InkPads", true, None::<&str>)?;

            let menu = Menu::with_items(
                app,
                &[
                    &status_item,
                    &account_item,
                    &last_event_item,
                    &sep1,
                    &open_item,
                    &toggle_item,
                    &folder_item,
                    &sep2,
                    &link_submenu,
                    &unlink_item,
                    &update_item,
                    &sep3,
                    &quit_item,
                ],
            )?;

            let mut tray_builder = TrayIconBuilder::new()
                .menu(&menu)
                .tooltip(format!("InkPads — {initial_state_str} ({acct_label})"))
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show_main_window(app),
                    "toggle" => {
                        let app_handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            let state = app_handle.state::<AppState>();
                            let paused = {
                                let mut cfg = state.config.write().await;
                                cfg.paused = !cfg.paused;
                                let _ = save_config(&cfg);
                                cfg.paused
                            };
                            let snapshot = {
                                let mut st = state.status.write().await;
                                st.paused = paused;
                                if st.replays_dir.is_some() {
                                    st.state = if paused {
                                        "Paused".to_string()
                                    } else {
                                        "Watching".to_string()
                                    };
                                }
                                st.clone()
                            };
                            if !paused {
                                let _ = state.requeue_tx.try_send(());
                            }
                            let _ = app_handle.emit("inkpads://status-changed", &snapshot);
                            tracing::info!(paused, "Toggled replay watcher");
                            refresh_tray_ui(&app_handle).await;
                        });
                    }
                    "folder" => pick_wows_folder(app.clone()),
                    "link_com" => trigger_link_account(app.clone(), "com"),
                    "link_eu" => trigger_link_account(app.clone(), "eu"),
                    "link_asia" => trigger_link_account(app.clone(), "asia"),
                    "unlink" => {
                        let app_handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            clear_session_token();
                            let state = app_handle.state::<AppState>();
                            *state.token.write().await = None;
                            {
                                let mut cfg = state.config.write().await;
                                cfg.linked_nickname = None;
                                cfg.linked_clan = None;
                                let _ = save_config(&cfg);
                            }
                            let snapshot = {
                                let mut st = state.status.write().await;
                                st.linked_account = None;
                                st.last_event = Some("Signed out".to_string());
                                st.clone()
                            };
                            let _ = app_handle.emit("inkpads://status-changed", &snapshot);
                            if let Some(win) = app_handle.get_webview_window("main") {
                                let _ = win.eval(
                                    "fetch('/api/auth/logout', { method: 'POST', credentials: 'include' }).finally(() => { try { sessionStorage.clear(); } catch(_) {} window.location.href = '/'; });",
                                );
                            }
                            tracing::info!("Signed out desktop & web session");
                            refresh_tray_ui(&app_handle).await;
                        });
                    }
                    "update" => {
                        let state = app.state::<AppState>();
                        check_for_updates_bg(app.clone(), Arc::clone(&state.status), true);
                    }
                    "quit" => {
                        tracing::info!("Quitting InkPads Desktop");
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                });

            if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder = tray_builder.icon(icon);
            }

            let tray = tray_builder.build(app)?;
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = app_handle.state::<AppState>();
                *state.tray_handles.write().await = Some(TrayHandles {
                    tray,
                    status_item,
                    account_item,
                    last_event_item,
                    toggle_item,
                });
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Keep running in the system tray when the main window is closed.
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running InkPads Desktop");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_tags_correctly() {
        assert!(is_newer_version("0.1.3", "0.1.4"));
        assert!(is_newer_version("0.1.3", "v0.2.0"));
        assert!(is_newer_version("0.1.3", "1.0.0"));
        assert!(!is_newer_version("0.1.3", "0.1.3"));
        assert!(!is_newer_version("0.1.3", "0.1.2"));
    }
}
