#[cfg(any(target_os = "macos", target_os = "windows"))]
mod capture;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[path = "capture_unsupported.rs"]
mod capture;
#[cfg(any(target_os = "windows", test))]
mod capture_hosts;
#[cfg(any(target_os = "macos", target_os = "windows", test))]
mod capture_health;
#[cfg(any(target_os = "macos", target_os = "windows", test))]
mod capture_pipeline;
mod cards;
mod background;
mod cloud_sync;
mod deck_access;
mod membership;
mod opponent_card_pool;
#[cfg(target_os = "macos")]
mod privileged;
#[cfg(target_os = "windows")]
#[path = "privileged_windows.rs"]
mod privileged;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[path = "privileged_unsupported.rs"]
mod privileged;
mod storage;
mod wire;

use capture::{CaptureState, CaptureStatus};
use serde::Serialize;
use serde_json::Value;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tauri::Manager;
use tauri_plugin_clipboard_manager::ClipboardExt;

#[cfg(target_os = "windows")]
fn hidden_windows_command(program: &str) -> Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(program);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}
#[cfg(desktop)]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TrackerEnvironment {
    client_installed: bool,
    client_running: bool,
    pid: Option<u32>,
    capture_mode: &'static str,
    capture: CaptureStatus,
}

pub(crate) fn pokemon_client_pid() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        let output = Command::new("pgrep")
            .args(["-x", "Pokemon TCG Live"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .and_then(|line| line.trim().parse::<u32>().ok())
    }

    #[cfg(target_os = "windows")]
    {
        let output = hidden_windows_command("tasklist")
            .args([
                "/FI",
                "IMAGENAME eq Pokemon TCG Live.exe",
                "/FO",
                "CSV",
                "/NH",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let line = String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()?
            .to_owned();
        let mut columns = line.split(',').map(|column| column.trim_matches('"'));
        let image_name = columns.next()?;
        let pid = columns.next()?;
        image_name
            .eq_ignore_ascii_case("Pokemon TCG Live.exe")
            .then(|| pid.parse::<u32>().ok())
            .flatten()
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

fn pokemon_client_installed() -> bool {
    #[cfg(target_os = "macos")]
    {
        return Path::new("/Applications/Pokemon TCG Live.app").exists();
    }
    #[cfg(target_os = "windows")]
    {
        let candidates = [
            std::env::var_os("USERPROFILE").map(|root| {
                Path::new(&root)
                    .join("The Pokémon Company International")
                    .join("Pokémon Trading Card Game Live")
                    .join("Pokemon TCG Live.exe")
            }),
            std::env::var_os("ProgramFiles").map(|root| {
                Path::new(&root)
                    .join("Pokemon Trading Card Game Live")
                    .join("Pokemon TCG Live.exe")
            }),
            std::env::var_os("LOCALAPPDATA").map(|root| {
                Path::new(&root)
                    .join("Programs")
                    .join("Pokemon Trading Card Game Live")
                    .join("Pokemon TCG Live.exe")
            }),
        ];
        return candidates.into_iter().flatten().any(|path| path.is_file());
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

fn capture_mode() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "existing-client"
    }
    #[cfg(target_os = "windows")]
    {
        "existing-client"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "review-only"
    }
}

#[tauri::command]
async fn open_leaderboard() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(|| {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            const LEADERBOARD_URL: &str = "https://victoryroad.app/trace/leaderboard";
            #[cfg(target_os = "macos")]
            let output = Command::new("/usr/bin/open").arg(LEADERBOARD_URL).output();
            #[cfg(target_os = "windows")]
            let output = hidden_windows_command("rundll32.exe")
                .args(["url.dll,FileProtocolHandler", LEADERBOARD_URL])
                .output();
            let output = output.map_err(|error| {
                format!("Could not launch your default browser for Leaderboards: {error}")
            })?;
            if output.status.success() {
                return Ok(());
            }
            let details = String::from_utf8_lossy(&output.stderr);
            let details = details.trim();
            if details.is_empty() {
                Err(format!(
                    "Could not open Leaderboards in your default browser ({})",
                    output.status
                ))
            } else {
                Err(format!(
                    "Could not open Leaderboards in your default browser ({}): {details}",
                    output.status
                ))
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Err("Opening Leaderboards is not supported on this platform".to_owned())
        }
    })
    .await
    .map_err(|error| format!("Could not finish opening Leaderboards: {error}"))?
}

#[tauri::command]
async fn tracker_environment(app: tauri::AppHandle) -> Result<TrackerEnvironment, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let pid = pokemon_client_pid();
        TrackerEnvironment {
            client_installed: pokemon_client_installed(),
            client_running: pid.is_some(),
            pid,
            capture_mode: capture_mode(),
            capture: capture::polled_status(&app, pid),
        }
    })
    .await
    .map_err(|error| format!("Could not check the capture setup: {error}"))
}

#[tauri::command]
async fn capture_status(app: tauri::AppHandle) -> Result<CaptureStatus, String> {
    // Certificate and helper checks invoke system commands. Keep them off the
    // UI thread so a slow OS response cannot freeze setup or the recorder UI.
    tauri::async_runtime::spawn_blocking(move || capture::status(&app))
        .await
        .map_err(|error| format!("Could not check recording status: {error}"))
}

#[tauri::command]
fn recent_match_operations(
    app: tauri::AppHandle,
    membership: tauri::State<'_, membership::Membership>,
    storage: tauri::State<'_, storage::MatchStorage>,
) -> Result<Vec<wire::CapturedOperation>, String> {
    capture::recent_operations(&app)
        .into_iter()
        .map(|operation| {
            let id = format!(
                "live-{}",
                operation.match_id.as_deref().unwrap_or(&operation.game_id)
            );
            if storage.replay_requires_pro(&id)? && !membership.has_full_history() {
                return Ok(None);
            }
            Ok(Some(storage.match_access(&id)?.project_operation(operation)))
        })
        .filter_map(|result| result.transpose())
        .collect()
}

async fn verify_replay_access(
    storage: &storage::MatchStorage,
    membership: &membership::Membership,
    cloud: &cloud_sync::CloudSync,
    id: &str,
) -> Result<(), String> {
    if storage.replay_requires_pro(id)? && !membership.has_full_history() {
        membership.refresh(cloud).await;
        membership.require_full_history()?;
    }
    Ok(())
}

#[tauri::command]
async fn import_legacy_reviews(
    storage: tauri::State<'_, storage::MatchStorage>,
    reviews: Vec<Value>,
    reducer_version: i64,
) -> Result<(), String> {
    let storage = storage.inner().clone();
    tauri::async_runtime::spawn_blocking(move || storage.import_legacy_reviews(reviews, reducer_version))
        .await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn initialize_tracker_storage(
    app: tauri::AppHandle,
    storage: tauri::State<'_, storage::MatchStorage>,
) -> Result<storage::StorageStatus, String> {
    let storage = storage.inner().clone();
    let legacy_path = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join("capture/operations.jsonl");
    tauri::async_runtime::spawn_blocking(move || {
        let imported = storage.import_legacy_jsonl(&legacy_path)?;
        storage.status(imported)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn list_match_summaries(
    storage: tauri::State<'_, storage::MatchStorage>,
    offset: i64,
    limit: i64,
) -> Result<Vec<storage::MatchSummary>, String> {
    let storage = storage.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        storage
            .list_summaries(offset, limit)?
            .into_iter()
            .map(|summary| storage.project_summary(summary))
            .collect::<Result<Vec<_>, String>>()
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn load_match_review(
    membership: tauri::State<'_, membership::Membership>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
    storage: tauri::State<'_, storage::MatchStorage>,
    match_id: String,
) -> Result<tauri::ipc::Response, String> {
    verify_replay_access(&storage, &membership, &cloud_sync, &match_id).await?;
    let storage = storage.inner().clone();
    let json = tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        let access = storage.match_access(&match_id)?;
        let value = storage
            .load_review(&match_id)?
            .map(|review| access.project_review(review))
            .unwrap_or(Value::Null);
        serde_json::to_string(&value).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(tauri::ipc::Response::new(json))
}

#[tauri::command]
async fn persist_match_review(
    storage: tauri::State<'_, storage::MatchStorage>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
    review: Value,
    reducer_version: i64,
) -> Result<storage::MatchSummary, String> {
    let storage = storage.inner().clone();
    let storage_for_persist = storage.clone();
    let summary = tauri::async_runtime::spawn_blocking(move || {
        let review = storage_for_persist.review_for_storage(review)?;
        let summary = storage_for_persist.persist_review(&review, reducer_version)?;
        storage_for_persist.project_summary(summary)
    })
    .await
    .map_err(|error| error.to_string())??;
    let cloud_sync = cloud_sync.inner().clone();
    tauri::async_runtime::spawn(async move {
        cloud_sync.sync_pending(storage).await;
    });
    Ok(summary)
}

#[tauri::command]
async fn share_match(
    storage: tauri::State<'_, storage::MatchStorage>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
    review: Value,
    reducer_version: i64,
) -> Result<cloud_sync::ShareLink, String> {
    let storage = storage.inner().clone();
    let (review, summary) = tauri::async_runtime::spawn_blocking(move || -> Result<_, String> {
        let review = storage.review_for_storage(review)?;
        let summary = storage.persist_review(&review, reducer_version)?;
        Ok((review, summary))
    })
    .await
    .map_err(|error| error.to_string())??;
    cloud_sync
        .share_review(&review, reducer_version, &summary)
        .await
}

#[tauri::command]
async fn load_match_operations(
    membership: tauri::State<'_, membership::Membership>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
    storage: tauri::State<'_, storage::MatchStorage>,
    match_id: String,
) -> Result<Vec<wire::CapturedOperation>, String> {
    verify_replay_access(&storage, &membership, &cloud_sync, &match_id).await?;
    let storage = storage.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<_>, String> {
        let access = storage.match_access(&match_id)?;
        Ok(storage
            .load_operations(&match_id)?
            .into_iter()
            .map(|operation| access.project_operation(operation))
            .collect())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn list_raw_match_ids(
    membership: tauri::State<'_, membership::Membership>,
    storage: tauri::State<'_, storage::MatchStorage>,
    pending_only: bool,
    reducer_version: i64,
    limit: i64,
) -> Result<Vec<String>, String> {
    let storage = storage.inner().clone();
    let full_history = membership.has_full_history();
    tauri::async_runtime::spawn_blocking(move || {
        storage.raw_match_ids(pending_only, reducer_version, limit)?
            .into_iter().filter_map(|id| match storage.replay_requires_pro(&id) {
                Ok(true) if !full_history => None,
                Ok(_) => Some(Ok(id)),
                Err(error) => Some(Err(error)),
            }).collect::<Result<Vec<_>, String>>()
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn request_capture_permission(app: tauri::AppHandle) -> Result<CaptureStatus, String> {
    tauri::async_runtime::spawn_blocking(move || capture::request_permission(&app))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn start_tracking(app: tauri::AppHandle) -> Result<CaptureStatus, String> {
    let background = app.state::<background::BackgroundState>();
    let _operation = background.operation.lock().await;
    let status = capture::start(app.clone()).await?;
    background.remember_recording(true)?;
    background::report_error(&app, None);
    Ok(status)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RepairResult {
    capture_ready: bool,
    pending_uploads: i64,
    messages: Vec<String>,
}

#[tauri::command]
async fn repair_trace(
    app: tauri::AppHandle,
    storage: tauri::State<'_, storage::MatchStorage>,
    cloud: tauri::State<'_, cloud_sync::CloudSync>,
) -> Result<RepairResult, String> {
    let background = app.state::<background::BackgroundState>();
    let _operation = background.operation.lock().await;
    // Never tear down a connection while the game is running, even if capture
    // cannot currently tell whether it is in a match.
    if pokemon_client_pid().is_some() {
        return Err("Finish your game and quit TCG Live, then click Fix Trace again. Your saved matches are safe.".into());
    }
    let mut messages = Vec::new();
    if !capture::status(&app).permission_ready {
        let permission_app = app.clone();
        let permission = tauri::async_runtime::spawn_blocking(move || capture::request_permission(&permission_app))
            .await.map_err(|error| error.to_string())?;
        if let Err(error) = permission {
            messages.push(format!("Capture permission still needs attention: {error}"));
        }
    }
    // Permission dialogs can take time; recheck before changing any route.
    if pokemon_client_pid().is_some() {
        return Err("TCG Live opened during repair. Quit it and click Fix Trace again.".into());
    }
    let started = match capture::start(app.clone()).await {
        Ok(_) => {
            background.remember_recording(true)?;
            capture::request_repair(&app);
            true
        }
        Err(error) => {
            messages.push(format!("Capture could not restart: {error}"));
            false
        }
    };
    // The existing manager performs the safe route refresh after confirmed exit.
    for _ in 0..if started { 20 } else { 0 } {
        let status = capture::status(&app);
        if status.route_active && status.last_error.is_none() && !capture::repair_pending(&app) { break; }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    storage.retry_cloud_uploads()?;
    let sync = tokio::time::timeout(std::time::Duration::from_secs(45), cloud.sync_pending(storage.inner().clone())).await;
    let (pending_uploads, _) = storage.cloud_sync_counts()?;
    if sync.is_err() || pending_uploads > 0 {
        messages.push(format!("{pending_uploads} uploads still pending. Trace will keep retrying while open."));
    } else {
        messages.push("Saved matches are synced.".into());
    }
    let status = capture::status(&app);
    let capture_ready = status.permission_ready && status.enabled && status.observer_running
        && status.route_active && !capture::repair_pending(&app) && !status.waiting_for_match_end && status.last_error.is_none();
    if capture_ready {
        messages.insert(0, "Capture is ready. Open TCG Live to record your next game.".into());
    } else if messages.len() == 1 {
        messages.insert(0, "Capture still needs attention. Check its status and try again.".into());
    }
    Ok(RepairResult { capture_ready, pending_uploads, messages })
}

#[tauri::command]
async fn open_membership_account(
    view: Option<String>,
    membership: tauri::State<'_, membership::Membership>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
) -> Result<(), String> {
    let url = membership.billing_url(&cloud_sync, view.as_deref()).await?;
    tauri::async_runtime::spawn_blocking(move || open_account_url(&url))
    .await
    .map_err(|_| "Could not open your account.")?
}

#[tauri::command]
async fn membership_status(
    membership: tauri::State<'_, membership::Membership>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
) -> Result<membership::MembershipStatus, String> {
    Ok(membership.refresh(&cloud_sync).await)
}

#[tauri::command]
async fn membership_link(
    membership: tauri::State<'_, membership::Membership>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
) -> Result<membership::MembershipLink, String> {
    let link = membership.link(&cloud_sync).await?;
    let url = link.verification_url.clone();
    tauri::async_runtime::spawn_blocking(move || open_account_url(&url))
        .await
        .map_err(|_| "Could not open account linking.")??;
    Ok(link)
}

fn open_account_url(url: &str) -> Result<(), String> {
    // The only caller passes a link validated against a fixed HTTPS origin/path.
    #[cfg(target_os = "macos")]
    let output = Command::new("/usr/bin/open").arg(url).output();
    #[cfg(target_os = "windows")]
    let output = hidden_windows_command("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url])
        .output();
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    return output
        .map_err(|_| "Could not open your browser.".to_owned())
        .and_then(|v| {
            if v.status.success() {
                Ok(())
            } else {
                Err("Could not open your browser.".into())
            }
        });
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = url;
        Err("Account linking is not supported on this platform.".into())
    }
}

#[tauri::command]
async fn membership_unlink(
    membership: tauri::State<'_, membership::Membership>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
) -> Result<membership::MembershipStatus, String> {
    membership.unlink(&cloud_sync).await
}

#[tauri::command]
async fn load_opponent_decklist(
    membership: tauri::State<'_, membership::Membership>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
    storage: tauri::State<'_, storage::MatchStorage>,
    match_id: String,
) -> Result<Value, String> {
    // Free captured decklists follow the same archive window as the replay.
    // Recent matches do not require a network request or linked membership.
    verify_replay_access(&storage, &membership, &cloud_sync, &match_id).await?;
    let storage = storage.inner().clone();
    tauri::async_runtime::spawn_blocking(move || storage.match_access(&match_id)?.opponent_deck())
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn load_opponent_deck_preview(
    membership: tauri::State<'_, membership::Membership>,
    cloud_sync: tauri::State<'_, cloud_sync::CloudSync>,
    storage: tauri::State<'_, storage::MatchStorage>,
    match_id: String,
) -> Result<Value, String> {
    // The server's account allowlist is authority; a frontend Boolean is not.
    membership.refresh(&cloud_sync).await;
    membership.require_opponent_card_pool()?;
    verify_replay_access(&storage, &membership, &cloud_sync, &match_id).await?;
    let storage = storage.inner().clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        opponent_card_pool::preview(&storage.match_access(&match_id)?, &storage.load_operations(&match_id)?)
    }).await.map_err(|e| e.to_string())??;
    membership.require_opponent_card_pool()?;
    Ok(result)
}

#[tauri::command]
async fn resolve_card_sources(
    app: tauri::AppHandle,
    storage: tauri::State<'_, storage::MatchStorage>,
    card_ids: Vec<String>,
) -> Result<Vec<cards::CardInfo>, String> {
    let storage = storage.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut cached = storage.load_cards(&card_ids)?;
        let retry_ids = cached
            .iter()
            .filter(|card| {
                card.image_path
                    .as_deref()
                    .is_none_or(|path| !Path::new(path).is_file())
            })
            .map(|card| card.id.clone())
            .collect::<std::collections::HashSet<_>>();
        let cached_ids = cached
            .iter()
            .map(|card| card.id.clone())
            .collect::<std::collections::HashSet<_>>();
        let missing = card_ids
            .iter()
            .filter(|id| !cached_ids.contains(*id) || retry_ids.contains(*id))
            .cloned()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            cached.retain(|card| !retry_ids.contains(&card.id));
            let resolved = cards::resolve(&app, missing)?;
            storage.save_cards(&resolved)?;
            cached.extend(resolved);
        }
        cached.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(cached)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn stop_tracking(app: tauri::AppHandle) -> Result<CaptureStatus, String> {
    let background = app.state::<background::BackgroundState>();
    let _operation = background.operation.lock().await;
    background.remember_recording(false)?;
    let status = capture::stop(&app);
    background::report_error(&app, None);
    Ok(status)
}

#[tauri::command]
fn write_clipboard_text(app: tauri::AppHandle, text: String) -> Result<(), String> {
    app.clipboard().write_text(text).map_err(|error| error.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_clipboard_manager::init());
        builder = builder.plugin(tauri_plugin_process::init());
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !background::is_background_launch(&args) { background::show_window(app); }
        }));
        builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
        builder = builder.on_tray_icon_event(|app, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                background::show_window(app);
            }
        });
    }
    builder
        .manage(Arc::new(CaptureState::default()))
        .setup(|app| {
            #[cfg(target_os = "windows")]
            if let Err(error) = privileged::recover_stale_route() {
                if let Ok(mut last_error) = app.state::<Arc<CaptureState>>().last_error.lock() {
                    *last_error = Some(format!(
                        "Trace could not repair a leftover Windows capture route: {error}"
                    ));
                }
            }
            let database_path = app.path().app_data_dir()?.join("trace.sqlite3");
            let storage =
                storage::MatchStorage::new(database_path).map_err(std::io::Error::other)?;
            storage.prepare_legacy_replay_snapshot(&app.path().app_data_dir()?.join("capture/operations.jsonl"))
                .map_err(std::io::Error::other)?;
            let cloud_sync_path = app.path().app_data_dir()?.join("cloud-sync.json");
            let cloud_sync = cloud_sync::CloudSync::new(cloud_sync_path);
            app.manage(storage.clone());
            app.manage(cloud_sync.clone());
            app.manage(background::BackgroundState::load(app.path().app_data_dir()?.join("background-recording.json")));
            let membership = membership::Membership::new();
            app.manage(membership.clone());
            let diagnostics_cloud = cloud_sync.clone();
            let diagnostics_storage = storage.clone();
            let diagnostics_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let app = diagnostics_app.clone();
                    if let Ok(status) = tauri::async_runtime::spawn_blocking(move || {
                        capture::polled_status(&app, pokemon_client_pid())
                    }).await {
                        diagnostics_cloud.report_diagnostics(status, &diagnostics_storage).await;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                }
            });
            let membership_cloud = cloud_sync.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    membership.refresh(&membership_cloud).await;
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                }
            });
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                loop {
                    cloud_sync.sync_pending(storage.clone()).await;
                    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                }
            });
            background::setup(app.handle())?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    api.prevent_close();
                    // Drop the webview, not the recorder. Reopening creates a
                    // fresh archive from SQLite, including games captured while
                    // no UI existed (or its event loop was suspended).
                    let _ = window.destroy();
                    #[cfg(target_os = "macos")]
                    let _ = window.app_handle().set_activation_policy(tauri::ActivationPolicy::Accessory);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            write_clipboard_text,
            open_leaderboard,
            membership_status,
            open_membership_account,
            membership_link,
            membership_unlink,
            load_opponent_decklist,
            load_opponent_deck_preview,
            tracker_environment,
            capture_status,
            recent_match_operations,
            initialize_tracker_storage,
            import_legacy_reviews,
            list_match_summaries,
            load_match_review,
            persist_match_review,
            share_match,
            load_match_operations,
            list_raw_match_ids,
            resolve_card_sources,
            request_capture_permission,
            start_tracking,
            repair_trace,
            stop_tracking,
            background::background_status,
            background::set_launch_at_login,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Trace")
        .run(|app, event| {
            match event {
                tauri::RunEvent::ExitRequested { code, api, .. } => {
                    if code.is_none() && app.webview_windows().is_empty() {
                        // Windows normally exits when its last window closes.
                        // The tray and native recorder still own this process.
                        api.prevent_exit();
                        return;
                    }
                    // Restart is protected by the updater's client-closed guard.
                    // Explicit quit must not pull the recorder out of a live game.
                    if code != Some(tauri::RESTART_EXIT_CODE) && pokemon_client_pid().is_some() {
                        api.prevent_exit();
                        background::report_error(app, Some("Finish your match and close Pokémon TCG Live before quitting Trace. Closing Trace's window keeps recording in the background.".into()));
                        background::show_window(app);
                    }
                }
                tauri::RunEvent::Exit => capture::shutdown(app),
                #[cfg(target_os = "macos")]
                tauri::RunEvent::Reopen { .. } => background::show_window(app),
                _ => {}
            }
        });
}

pub fn run_privileged_helper_if_requested() -> bool {
    background::uninstall_if_requested() || privileged::run_if_requested()
}
