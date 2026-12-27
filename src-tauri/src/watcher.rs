use crate::auth::clear_session_token;
use crate::replay::{parse_temp_arena_info, probe_replay_header};
use crate::uploader::{UploadError, UploadOutcome, UploaderClient};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tauri::Emitter;
use tokio::sync::{mpsc, RwLock};
use tracing::{error, info, warn};

const RETRY_DELAYS_SECS: [u64; 4] = [45, 120, 300, 600];
const STARTUP_SCAN_MAX_AGE_SECS: u64 = 24 * 60 * 60;
const STARTUP_SCAN_LIMIT: usize = 25;

#[derive(Debug, Clone, Serialize)]
pub struct WatcherStatus {
    pub replays_dir: Option<String>,
    pub paused: bool,
    pub state: String,
    pub linked_account: Option<String>,
    pub last_event: Option<String>,
}

impl Default for WatcherStatus {
    fn default() -> Self {
        Self {
            replays_dir: None,
            paused: false,
            state: "Idle".to_string(),
            linked_account: None,
            last_event: None,
        }
    }
}

fn is_eligible_replay(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".wowsreplay") && lower != "temp.wowsreplay"
}

fn is_temp_arena_info(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.eq_ignore_ascii_case("tempArenaInfo.json")
}

#[derive(Debug, Clone)]
enum TempArenaEvent {
    Updated(PathBuf),
    Removed(PathBuf),
}

fn find_existing_temp_arena_info(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && is_temp_arena_info(&p) {
            return Some(p);
        }
        if p.is_dir() {
            if let Ok(sub_entries) = std::fs::read_dir(&p) {
                for sub in sub_entries.flatten() {
                    let sp = sub.path();
                    if sp.is_file() && is_temp_arena_info(&sp) {
                        return Some(sp);
                    }
                }
            }
        }
    }
    None
}

fn spawn_temp_arena_check(dir: Option<PathBuf>, temp_tx: mpsc::Sender<TempArenaEvent>) {
    let Some(target) = dir else {
        return;
    };
    if !target.exists() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let found = tokio::task::spawn_blocking(move || find_existing_temp_arena_info(&target))
            .await
            .ok()
            .flatten();
        if let Some(path) = found {
            let _ = temp_tx.send(TempArenaEvent::Updated(path)).await;
        }
    });
}

/// Scans `dir` (up to depth 2 for versioned replay folders) for recent `.wowsreplay` files.
fn collect_recent_replays(dir: &Path) -> Vec<PathBuf> {
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(STARTUP_SCAN_MAX_AGE_SECS))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();

    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && is_eligible_replay(&p) {
            if let Ok(meta) = entry.metadata() {
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if mtime >= cutoff {
                    found.push((mtime, p));
                }
            }
        } else if p.is_dir() {
            if let Ok(sub_entries) = std::fs::read_dir(&p) {
                for sub in sub_entries.flatten() {
                    let sp = sub.path();
                    if sp.is_file() && is_eligible_replay(&sp) {
                        if let Ok(meta) = sub.metadata() {
                            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                            if mtime >= cutoff {
                                found.push((mtime, sp));
                            }
                        }
                    }
                }
            }
        }
    }

    // Newest first, capped so startup scans never spike I/O on massive archives.
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found
        .into_iter()
        .take(STARTUP_SCAN_LIMIT)
        .map(|(_, p)| p)
        .collect()
}

fn spawn_catchup_scan(dir: Option<PathBuf>, fs_tx: mpsc::Sender<PathBuf>) {
    let Some(target) = dir else {
        return;
    };
    if !target.exists() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let files = tokio::task::spawn_blocking(move || collect_recent_replays(&target))
            .await
            .unwrap_or_default();
        if !files.is_empty() {
            info!(count = files.len(), "Catch-up scan queued recent replays");
        }
        for path in files {
            if fs_tx.send(path).await.is_err() {
                break;
            }
        }
    });
}

/// Waits until file size and mtime stabilize (and the game releases its write lock).
async fn wait_for_stabilization(path: &Path) -> Option<u64> {
    let mut prev_len: Option<u64> = None;
    let mut prev_mtime: Option<SystemTime> = None;

    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let Ok(meta) = tokio::fs::metadata(path).await else {
            return None;
        };
        if !meta.is_file() {
            return None;
        }
        let len = meta.len();
        let mtime = meta.modified().ok();

        if len > 12 && prev_len == Some(len) && prev_mtime == mtime {
            // Confirm file is readable (not exclusively locked by WoWS).
            if std::fs::File::open(path).is_ok() {
                return Some(len);
            }
        }

        prev_len = Some(len);
        prev_mtime = mtime;
    }

    None
}

async fn publish_event(app: &tauri::AppHandle, status: &Arc<RwLock<WatcherStatus>>, msg: String) {
    let snapshot = {
        let mut st = status.write().await;
        st.last_event = Some(msg);
        st.clone()
    };
    let _ = app.emit("inkpads://status-changed", &snapshot);
    crate::refresh_tray_ui(app).await;
}

fn schedule_retry(
    path: PathBuf,
    retry_counts: Arc<RwLock<HashMap<PathBuf, u8>>>,
    fs_tx: mpsc::Sender<PathBuf>,
) -> Option<u64> {
    tauri::async_runtime::spawn(async move {
        let delay_secs = {
            let mut counts = retry_counts.write().await;
            let count = counts.get(&path).copied().unwrap_or(0);
            if (count as usize) >= RETRY_DELAYS_SECS.len() {
                return;
            }
            counts.insert(path.clone(), count + 1);
            RETRY_DELAYS_SECS[count as usize]
        };
        info!(file = %path.display(), delay_secs, "Scheduled replay retry");
        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
        let _ = fs_tx.send(path).await;
    });
    None
}

pub fn spawn_watcher(
    app: tauri::AppHandle,
    status: Arc<RwLock<WatcherStatus>>,
    token_slot: Arc<RwLock<Option<String>>>,
    mut dir_rx: mpsc::Receiver<Option<PathBuf>>,
    mut requeue_rx: mpsc::Receiver<()>,
    initial_dir: Option<PathBuf>,
) {
    tauri::async_runtime::spawn(async move {
        let uploader = Arc::new(UploaderClient::new());
        let processed = Arc::new(RwLock::new(HashSet::<(PathBuf, u64)>::new()));
        let in_flight = Arc::new(RwLock::new(HashSet::<PathBuf>::new()));
        let pending_unlinked = Arc::new(RwLock::new(Vec::<PathBuf>::new()));
        let retry_counts = Arc::new(RwLock::new(HashMap::<PathBuf, u8>::new()));
        let active_temp_arena = Arc::new(RwLock::new(Option::<(PathBuf, String)>::None));
        let (fs_tx, mut fs_rx) = mpsc::channel::<PathBuf>(128);
        let (temp_tx, mut temp_rx) = mpsc::channel::<TempArenaEvent>(64);

        let mut watcher: Option<RecommendedWatcher> = None;
        let mut current_dir = initial_dir;

        let configure_watcher = |dir: Option<PathBuf>,
                                 watcher_slot: &mut Option<RecommendedWatcher>,
                                 fs_tx: &mpsc::Sender<PathBuf>,
                                 temp_tx: &mpsc::Sender<TempArenaEvent>| {
            *watcher_slot = None;
            let Some(ref target) = dir else {
                return;
            };
            if !target.exists() {
                return;
            }
            let tx = fs_tx.clone();
            let t_tx = temp_tx.clone();
            match notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
                if let Ok(event) = res {
                    if matches!(
                        event.kind,
                        EventKind::Create(_) | EventKind::Modify(_)
                    ) {
                        for p in event.paths {
                            if is_eligible_replay(&p) {
                                let _ = tx.try_send(p);
                            } else if is_temp_arena_info(&p) {
                                let _ = t_tx.try_send(TempArenaEvent::Updated(p));
                            }
                        }
                    } else if matches!(event.kind, EventKind::Remove(_)) {
                        for p in event.paths {
                            if is_temp_arena_info(&p) {
                                let _ = t_tx.try_send(TempArenaEvent::Removed(p));
                            }
                        }
                    }
                }
            }) {
                Ok(mut w) => {
                    if let Err(e) = w.watch(target, RecursiveMode::Recursive) {
                        error!(error = %e, path = %target.display(), "Failed to watch replays directory");
                    } else {
                        info!(path = %target.display(), "Watching WoWS replays directory");
                        *watcher_slot = Some(w);
                    }
                }
                Err(e) => {
                    error!(error = %e, "Failed to initialize filesystem watcher");
                }
            }
        };

        configure_watcher(current_dir.clone(), &mut watcher, &fs_tx, &temp_tx);
        {
            let snapshot = {
                let mut st = status.write().await;
                st.replays_dir = current_dir.as_ref().map(|p| p.display().to_string());
                st.state = if watcher.is_some() {
                    if st.paused {
                        "Paused".to_string()
                    } else {
                        "Watching".to_string()
                    }
                } else {
                    "WoWS Folder Not Found".to_string()
                };
                st.clone()
            };
            let _ = app.emit("inkpads://status-changed", &snapshot);
        }

        if !status.read().await.paused && token_slot.read().await.is_some() {
            spawn_catchup_scan(current_dir.clone(), fs_tx.clone());
            spawn_temp_arena_check(current_dir.clone(), temp_tx.clone());
        }

        loop {
            tokio::select! {
                Some(new_dir) = dir_rx.recv() => {
                    current_dir = new_dir.clone();
                    configure_watcher(new_dir.clone(), &mut watcher, &fs_tx, &temp_tx);
                    let snapshot = {
                        let mut st = status.write().await;
                        st.replays_dir = new_dir.as_ref().map(|p| p.display().to_string());
                        st.state = if watcher.is_some() {
                            if st.paused { "Paused".to_string() } else { "Watching".to_string() }
                        } else {
                            "WoWS Folder Not Found".to_string()
                        };
                        st.clone()
                    };
                    let _ = app.emit("inkpads://status-changed", &snapshot);
                    if !snapshot.paused && token_slot.read().await.is_some() {
                        spawn_catchup_scan(current_dir.clone(), fs_tx.clone());
                        spawn_temp_arena_check(current_dir.clone(), temp_tx.clone());
                    }
                }
                Some(_) = requeue_rx.recv() => {
                    if status.read().await.paused {
                        continue;
                    }
                    let queued = {
                        let mut pending = pending_unlinked.write().await;
                        std::mem::take(&mut *pending)
                    };
                    for p in queued {
                        let _ = fs_tx.send(p).await;
                    }
                    if token_slot.read().await.is_some() {
                        spawn_catchup_scan(current_dir.clone(), fs_tx.clone());
                        spawn_temp_arena_check(current_dir.clone(), temp_tx.clone());
                    }
                }
                Some(temp_ev) = temp_rx.recv() => {
                    if status.read().await.paused {
                        continue;
                    }
                    let token = token_slot.read().await.clone();
                    match temp_ev {
                        TempArenaEvent::Updated(path) => {
                            let uploader_clone = Arc::clone(&uploader);
                            let active_clone = Arc::clone(&active_temp_arena);
                            let app_clone = app.clone();
                            let status_clone = Arc::clone(&status);
                            let token_slot_clone = Arc::clone(&token_slot);
                            tauri::async_runtime::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                if !path.exists() {
                                    return;
                                }
                                let parsed = match tokio::task::spawn_blocking({
                                    let p = path.clone();
                                    move || parse_temp_arena_info(&p)
                                }).await {
                                    Ok(Ok(info)) => info,
                                    Ok(Err(e)) => {
                                        warn!(file = %path.display(), error = %e, "Failed to parse tempArenaInfo.json");
                                        return;
                                    }
                                    Err(_) => return,
                                };

                                // Strict Clan-Battles-only + zero-resource scrim/training guard
                                if !parsed.is_clan_battle {
                                    info!(match_type = %parsed.match_type, "Ignored non-CB tempArenaInfo.json");
                                    return;
                                }

                                {
                                    let mut guard = active_clone.write().await;
                                    if let Some((_, ref prev_fp)) = *guard {
                                        if prev_fp == &parsed.fingerprint {
                                            return;
                                        }
                                    }
                                    *guard = Some((path.clone(), parsed.fingerprint.clone()));
                                }

                                let _ = app_clone.emit("inkpads://temp-arena-detected", &parsed);
                                let msg = format!("CB Match Loaded: {} vs [{}]", parsed.map_name, parsed.enemy_clan);
                                publish_event(&app_clone, &status_clone, msg).await;

                                if let Some(tok) = token {
                                    let payload = serde_json::json!({
                                        "event": "match_start",
                                        "fingerprint": parsed.fingerprint,
                                        "map_name": parsed.map_name,
                                        "date_time": parsed.date_time,
                                        "friendly_clan": parsed.friendly_clan,
                                        "enemy_clan": parsed.enemy_clan,
                                        "enemy_clan_majority_count": parsed.enemy_clan_majority_count,
                                        "friendly_players": parsed.friendly_players,
                                        "enemy_players": parsed.enemy_players
                                    });
                                    if let Err(UploadError::Unauthorized) = uploader_clone.send_zen_match_event(payload, Some(&tok)).await {
                                        clear_session_token();
                                        *token_slot_clone.write().await = None;
                                    }
                                }
                            });
                        }
                        TempArenaEvent::Removed(path) => {
                            let uploader_clone = Arc::clone(&uploader);
                            let active_clone = Arc::clone(&active_temp_arena);
                            let app_clone = app.clone();
                            let status_clone = Arc::clone(&status);
                            let token_slot_clone = Arc::clone(&token_slot);
                            tauri::async_runtime::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                if path.exists() {
                                    return;
                                }
                                let cleared_fp = {
                                    let mut guard = active_clone.write().await;
                                    match guard.take() {
                                        Some((_, fp)) => Some(fp),
                                        None => None,
                                    }
                                };
                                let Some(fp) = cleared_fp else {
                                    return;
                                };
                                let _ = app_clone.emit("inkpads://temp-arena-cleared", serde_json::json!({ "fingerprint": fp }));
                                publish_event(&app_clone, &status_clone, "CB Match Ended — awaiting replay".to_string()).await;

                                if let Some(tok) = token {
                                    let payload = serde_json::json!({
                                        "event": "match_end",
                                        "fingerprint": fp
                                    });
                                    if let Err(UploadError::Unauthorized) = uploader_clone.send_zen_match_event(payload, Some(&tok)).await {
                                        clear_session_token();
                                        *token_slot_clone.write().await = None;
                                    }
                                }
                            });
                        }
                    }
                }
                Some(path) = fs_rx.recv() => {
                    if status.read().await.paused {
                        continue;
                    }
                    {
                        let mut active = in_flight.write().await;
                        if !active.insert(path.clone()) {
                            continue;
                        }
                    }
                    let app_clone = app.clone();
                    let status_clone = Arc::clone(&status);
                    let uploader_clone = Arc::clone(&uploader);
                    let processed_clone = Arc::clone(&processed);
                    let in_flight_clone = Arc::clone(&in_flight);
                    let pending_unlinked_clone = Arc::clone(&pending_unlinked);
                    let retry_counts_clone = Arc::clone(&retry_counts);
                    let token_clone = Arc::clone(&token_slot);
                    let fs_tx_clone = fs_tx.clone();

                    tauri::async_runtime::spawn(async move {
                        let size = wait_for_stabilization(&path).await;
                        in_flight_clone.write().await.remove(&path);
                        let Some(size) = size else {
                            return;
                        };

                        {
                            let seen = processed_clone.read().await;
                            if seen.contains(&(path.clone(), size)) {
                                return;
                            }
                        }

                        let probe = match tokio::task::spawn_blocking({
                            let p = path.clone();
                            move || probe_replay_header(&p)
                        })
                        .await
                        {
                            Ok(Ok(probe)) => probe,
                            Ok(Err(e)) => {
                                warn!(file = %path.display(), error = %e, "Header probe failed");
                                return;
                            }
                            Err(e) => {
                                warn!(file = %path.display(), error = %e, "Probe task panicked");
                                return;
                            }
                        };

                        // Non-Clan-Battle replays can be marked processed immediately (0 network calls).
                        if !probe.is_clan_battle {
                            processed_clone.write().await.insert((path.clone(), size));
                            info!(match_type = %probe.match_type, file = %probe.filename, "Ignored local non-CB match");
                            return;
                        }

                        let token = token_clone.read().await.clone();
                        if token.is_none() {
                            {
                                let mut pending = pending_unlinked_clone.write().await;
                                if !pending.contains(&path) {
                                    if pending.len() >= 200 {
                                        pending.remove(0);
                                    }
                                    pending.push(path.clone());
                                }
                            }
                            let msg = format!(
                                "Clan Battle detected ({}) — sign in to upload",
                                probe.filename
                            );
                            info!(event = %msg);
                            publish_event(&app_clone, &status_clone, msg).await;
                            return;
                        }

                        // Stagger Clan Battle preflight calls (1–4s) so caller & backup don't burst simultaneously.
                        let jitter_ms = 1000 + (uuid::Uuid::new_v4().as_u128() % 3000) as u64;
                        tokio::time::sleep(Duration::from_millis(jitter_ms)).await;

                        match uploader_clone
                            .process_replay(&path, &probe, token.as_deref())
                            .await
                        {
                            Ok(outcome) => match outcome {
                                UploadOutcome::SkippedNonCb(r) => {
                                    processed_clone.write().await.insert((path.clone(), size));
                                    retry_counts_clone.write().await.remove(&path);
                                    info!(reason = %r, file = %probe.filename, "Skipped replay");
                                }
                                UploadOutcome::SkippedDuplicate(r) => {
                                    processed_clone.write().await.insert((path.clone(), size));
                                    retry_counts_clone.write().await.remove(&path);
                                    let msg = format!("Duplicate skipped: {}", probe.filename);
                                    info!(reason = %r, event = %msg);
                                    publish_event(&app_clone, &status_clone, msg).await;
                                }
                                UploadOutcome::WinStatsRecorded { arena_id } => {
                                    processed_clone.write().await.insert((path.clone(), size));
                                    retry_counts_clone.write().await.remove(&path);
                                    let msg = format!("CB Win stats recorded: {}", probe.filename);
                                    info!(event = %msg);
                                    publish_event(&app_clone, &status_clone, msg).await;
                                    let _ = uploader_clone.send_zen_match_event(serde_json::json!({
                                        "event": "replay_processed",
                                        "arena_id": arena_id,
                                        "fingerprint": probe.fingerprint,
                                        "map_name": probe.map_name,
                                        "enemy_clan": probe.enemy_clan,
                                        "action": "WIN_STATS_ONLY",
                                        "team_win": true
                                    }), token.as_deref()).await;
                                }
                                UploadOutcome::UploadedForRender { action, arena_id } => {
                                    processed_clone.write().await.insert((path.clone(), size));
                                    retry_counts_clone.write().await.remove(&path);
                                    let msg = format!("Queued ({action}): {}", probe.filename);
                                    info!(event = %msg);
                                    publish_event(&app_clone, &status_clone, msg).await;
                                    let team_win = action == "WIN_TEMP_BUFFER";
                                    let _ = uploader_clone.send_zen_match_event(serde_json::json!({
                                        "event": "replay_processed",
                                        "arena_id": arena_id,
                                        "fingerprint": probe.fingerprint,
                                        "map_name": probe.map_name,
                                        "enemy_clan": probe.enemy_clan,
                                        "action": action,
                                        "team_win": team_win
                                    }), token.as_deref()).await;
                                }
                                UploadOutcome::PendingOutcome(reason) => {
                                    let attempts = retry_counts_clone
                                        .read()
                                        .await
                                        .get(&path)
                                        .copied()
                                        .unwrap_or(0);
                                    if (attempts as usize) < RETRY_DELAYS_SECS.len() {
                                        schedule_retry(
                                            path.clone(),
                                            Arc::clone(&retry_counts_clone),
                                            fs_tx_clone.clone(),
                                        );
                                        let msg = format!(
                                            "Match in progress ({}) — retrying soon",
                                            probe.filename
                                        );
                                        info!(reason = %reason, event = %msg);
                                        publish_event(&app_clone, &status_clone, msg).await;
                                    } else {
                                        processed_clone.write().await.insert((path.clone(), size));
                                        retry_counts_clone.write().await.remove(&path);
                                        let msg = format!(
                                            "Outcome still unresolved after retries: {}",
                                            probe.filename
                                        );
                                        warn!(reason = %reason, event = %msg);
                                        publish_event(&app_clone, &status_clone, msg).await;
                                    }
                                }
                            },
                            Err(UploadError::Unauthorized) => {
                                warn!("Session token expired (401); clearing stored credential");
                                clear_session_token();
                                *token_clone.write().await = None;
                                {
                                    let mut pending = pending_unlinked_clone.write().await;
                                    if !pending.contains(&path) {
                                        pending.push(path.clone());
                                    }
                                }
                                let snapshot = {
                                    let mut st = status_clone.write().await;
                                    st.linked_account = None;
                                    st.last_event = Some("Session expired — please sign in again".to_string());
                                    st.clone()
                                };
                                let _ = app_clone.emit("inkpads://status-changed", &snapshot);
                                crate::refresh_tray_ui(&app_clone).await;
                            }
                            Err(e) => {
                                error!(file = %probe.filename, error = %e, "Replay upload failed");
                                schedule_retry(
                                    path.clone(),
                                    Arc::clone(&retry_counts_clone),
                                    fs_tx_clone.clone(),
                                );
                                publish_event(
                                    &app_clone,
                                    &status_clone,
                                    format!("Upload retry queued ({}): {e}", probe.filename),
                                )
                                .await;
                            }
                        }
                    });
                }
            }
        }
    });
}
