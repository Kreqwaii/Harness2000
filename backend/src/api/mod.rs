pub mod attachments;
pub mod browser;
pub mod chat_stream;
pub mod chats;
pub mod events;
pub mod files;
pub mod mcp;
pub mod projects;
pub mod prompter;
pub mod providers;
pub mod remote;
pub mod stt;
pub mod system;
pub mod tasks;
pub mod terminals;
pub mod usage;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::{
    extract::{DefaultBodyLimit, Query, State},
    http::StatusCode,
    routing::{get, patch, post},
    Json, Router,
};
use serde_json::{json, Value};
use tower_http::{
    cors::CorsLayer,
    services::{ServeDir, ServeFile},
};

use crate::state::AppState;

const MAX_SEND_MESSAGE_BODY_BYTES: usize = 256 * 1024 * 1024;

/// Builds the HTTP and SSE API router with permissive CORS.
#[allow(dead_code)]
pub fn router(state: AppState) -> Router {
    api_router(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            usage::usage_guard_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state,
            remote::tunnel_auth_middleware,
        ))
        .layer(CorsLayer::permissive())
}

/// Builds the HTTP and SSE API router with SPA static asset serving fallback from `frontend_dist_dir`.
pub fn router_with_dist(state: AppState, frontend_dist_dir: PathBuf) -> Router {
    let spa_service = ServeDir::new(&frontend_dist_dir)
        .not_found_service(ServeFile::new(frontend_dist_dir.join("index.html")));
    api_router(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            usage::usage_guard_middleware,
        ))
        .fallback_service(spa_service)
        .layer(axum::middleware::from_fn_with_state(
            state,
            remote::tunnel_auth_middleware,
        ))
        .layer(CorsLayer::permissive())
}

fn api_router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/usage/status", get(usage::get_usage_status))
        .route("/api/usage/heartbeat", post(usage::post_usage_heartbeat))
        .route(
            "/api/usage/urgent/:id/claim",
            post(usage::post_claim_urgent_alert),
        )
        .route(
            "/api/usage/urgent/dismiss",
            post(usage::post_dismiss_urgent_session),
        )
        .route("/api/system/update-status", get(system::get_update_status))
        .route("/api/system/restart", post(system::post_restart))
        .route("/api/system/activity", get(system::get_activity))
        .route(
            "/api/system/settings",
            get(system::get_settings).put(system::put_settings),
        )
        .route(
            "/api/system/notifications/test",
            post(system::post_test_notification),
        )
        .route(
            "/api/system/notifications/sound",
            get(system::get_notification_sound)
                .post(system::upload_notification_sound)
                .delete(system::delete_notification_sound)
                .layer(DefaultBodyLimit::max(
                    crate::notifications::MAX_SOUND_UPLOAD_BYTES,
                )),
        )
        .route("/api/remote/session", get(remote::get_session))
        .route("/api/remote/auth", post(remote::auth_pin))
        .route("/api/remote/logout", post(remote::logout))
        .route(
            "/api/remote/settings",
            get(remote::get_settings).put(remote::update_settings),
        )
        .route("/api/open-rules-folder", post(open_rules_folder))
        .route("/api/rules/catalog", get(get_rules_catalog))
        .route("/api/rules/pick-file", post(projects::pick_rule_file))
        .route("/api/files/read", get(files::read_file_for_viewer))
        .route("/api/files/reveal", post(files::reveal_file_in_explorer))
        .route(
            "/api/files/preview/*file_path",
            get(files::serve_file_preview),
        )
        .route("/api/browser/ports", get(browser::list_local_ports))
        .route(
            "/api/browser/proxy/:scheme/:host/:port",
            axum::routing::any(browser::proxy_localhost_no_slash)
                .layer(DefaultBodyLimit::max(browser::MAX_PROXY_REQ_BODY_BYTES)),
        )
        .route(
            "/api/browser/proxy/:scheme/:host/:port/",
            axum::routing::any(browser::proxy_localhost_slash)
                .layer(DefaultBodyLimit::max(browser::MAX_PROXY_REQ_BODY_BYTES)),
        )
        .route(
            "/api/browser/proxy/:scheme/:host/:port/*rest",
            axum::routing::any(browser::proxy_localhost_path)
                .layer(DefaultBodyLimit::max(browser::MAX_PROXY_REQ_BODY_BYTES)),
        )
        .route("/api/events", get(events::stream_events))
        .route(
            "/api/events/watch",
            axum::routing::put(events::update_events_watch),
        )
        .route(
            "/api/projects",
            get(projects::list_projects).post(projects::create_project),
        )
        .route(
            "/api/projects/pick-folder",
            post(projects::pick_project_folder),
        )
        .route(
            "/api/projects/:id",
            patch(projects::update_project).delete(projects::delete_project),
        )
        .route(
            "/api/terminals",
            get(terminals::list_terminals),
        )
        .route(
            "/api/terminals/:id",
            axum::routing::delete(terminals::delete_terminal),
        )
        .route(
            "/api/terminals/:id/stdin",
            post(terminals::send_terminal_stdin),
        )
        .route(
            "/api/providers",
            get(providers::list_providers).post(providers::create_provider),
        )
        .route(
            "/api/providers/:id",
            patch(providers::update_provider).delete(providers::delete_provider),
        )
        .route(
            "/api/providers/:id/models",
            get(providers::fetch_models).put(providers::save_selected_models),
        )
        .route(
            "/api/chats",
            get(chats::list_chats).post(chats::create_chat),
        )
        .route("/api/side-chats", get(chats::list_all_side_chats))
        .route("/api/chats/search", get(chats::search_chats))
        .route(
            "/api/chats/:id",
            get(chats::get_chat)
                .patch(chats::update_chat)
                .delete(chats::delete_chat),
        )
        .route(
            "/api/chats/:id/send",
            post(chat_stream::send_message)
                .layer(DefaultBodyLimit::max(MAX_SEND_MESSAGE_BODY_BYTES)),
        )
        .route(
            "/api/prompter/stream",
            post(prompter::stream_prompter)
                .layer(DefaultBodyLimit::max(MAX_SEND_MESSAGE_BODY_BYTES)),
        )
        .route("/api/attachments/:id", get(attachments::get_attachment))
        .route(
            "/api/chats/:id/messages/:message_id/tool-calls/:tool_call_id",
            get(chats::get_message_tool_call),
        )
        .route("/api/chats/:id/subagents", get(chats::get_chat_subagents))
        .route("/api/chats/:id/side-chats", post(chats::create_side_chat))
        .route(
            "/api/chats/:id/tasks",
            get(tasks::list_tasks).post(tasks::create_task),
        )
        .route("/api/chats/:id/tasks/state", get(tasks::get_task_state))
        .route(
            "/api/chats/:id/tasks/clear-completed",
            post(tasks::clear_completed_tasks),
        )
        .route(
            "/api/chats/:id/tasks/:task_id",
            patch(tasks::update_task).delete(tasks::delete_task),
        )
        .route("/api/chats/:id/stop", post(chats::stop_chat))
        .route("/api/chats/:id/compact", post(chat_stream::compact_chat))
        .route("/api/chats/:id/rewind", post(chats::rewind_chat))
        .route("/api/chats/:id/choice", post(chats::submit_choice))
        .route(
            "/api/chats/:id/tool-approval",
            post(chats::submit_tool_approval),
        )
        .route("/api/chats/:id/title/wait", get(chats::wait_chat_title))
        .route(
            "/api/mcp-servers",
            get(mcp::list_servers).post(mcp::create_server),
        )
        .route(
            "/api/mcp-servers/:id",
            patch(mcp::update_server).delete(mcp::delete_server),
        )
        .route(
            "/api/mcp-servers/:id/reconnect",
            post(mcp::reconnect_server),
        )
        .route("/api/stt/status", get(stt::get_status))
        .route("/api/stt/start", post(stt::start_recording))
        .route("/api/stt/stop", post(stt::stop_recording))
        .route("/api/stt/cancel", post(stt::cancel_recording))
        .route(
            "/api/stt/transcribe",
            post(stt::transcribe_audio)
                .layer(DefaultBodyLimit::max(MAX_SEND_MESSAGE_BODY_BYTES)),
        )
        .with_state(state)
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true }))
}

#[derive(serde::Deserialize)]
struct RulesCatalogQuery {
    profile: Option<String>,
    project_id: Option<String>,
}

async fn get_rules_catalog(
    State(state): State<AppState>,
    Query(q): Query<RulesCatalogQuery>,
) -> Result<Json<crate::customizations::RulesCatalogResponse>, crate::error::AppError> {
    let project_path = match q
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(project_id) => {
            let project = crate::db::projects::get_project(&state.db, project_id).await?;
            Some(PathBuf::from(project.path))
        }
        None => None,
    };

    let catalog = crate::customizations::list_rules_catalog(
        Some(&state.config_dir),
        project_path.as_deref(),
        q.profile.as_deref(),
    );
    Ok(Json(catalog))
}

async fn open_rules_folder(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let rules_dir = resolve_rules_dir(&state.config_dir).map_err(|err| {
        tracing::error!(error = %err, "Failed to prepare rules directory");
        (StatusCode::INTERNAL_SERVER_ERROR, err)
    })?;

    let dir_for_log = rules_dir.clone();
    tokio::task::spawn_blocking(move || open_folder_in_explorer(&rules_dir))
        .await
        .map_err(|err| {
            let msg = format!("Open rules folder task failed: {err}");
            tracing::error!(error = %msg);
            (StatusCode::INTERNAL_SERVER_ERROR, msg)
        })?
        .map_err(|err| {
            tracing::error!(path = %dir_for_log.display(), error = %err, "Failed to open rules folder");
            (StatusCode::INTERNAL_SERVER_ERROR, err)
        })?;

    Ok(Json(json!({ "ok": true })))
}

fn resolve_rules_dir(config_dir: &Path) -> Result<PathBuf, String> {
    let joined = config_dir.join("rules");
    std::fs::create_dir_all(&joined)
        .map_err(|err| format!("Failed to prepare rules directory: {err}"))?;

    let abs = std::path::absolute(&joined).unwrap_or(joined);
    #[cfg(windows)]
    {
        let raw = abs.to_string_lossy();
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(stripped));
        }
    }
    Ok(abs)
}

fn normalize_explorer_path(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let cleaned = crate::tools::job_object::strip_verbatim_prefix(&abs);
    #[cfg(windows)]
    {
        PathBuf::from(cleaned.replace('/', r"\"))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(cleaned)
    }
}

#[cfg(windows)]
fn format_explorer_select_arg(path: &Path) -> Result<String, String> {
    let normalized = normalize_explorer_path(path);
    let path_str = normalized.to_string_lossy();
    if path_str.contains('"') {
        return Err("Path contains invalid quote character".to_string());
    }
    Ok(format!("/select,\"{path_str}\""))
}

#[cfg(windows)]
fn open_folder_in_explorer(dir: &Path) -> Result<(), String> {
    reveal_path_in_explorer(dir, false)
}

#[cfg(windows)]
pub(crate) fn reveal_path_in_explorer(target: &Path, select_item: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    const EXPLORER_POLL_INTERVAL: Duration = Duration::from_millis(25);
    const EXPLORER_WINDOW_TIMEOUT: Duration = Duration::from_millis(2000);
    const EXPLORER_EXISTING_TIMEOUT: Duration = Duration::from_millis(450);

    let normalized = normalize_explorer_path(target);
    let folder_for_title = if select_item {
        normalized.parent().unwrap_or(&normalized)
    } else {
        &normalized
    };
    let folder_name = folder_for_title
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_lowercase();

    let before = explorer_win::list_visible_explorer_windows();
    let has_existing_match = !folder_name.is_empty()
        && before
            .iter()
            .any(|(_, title)| title.to_lowercase().contains(&folder_name));
    explorer_win::allow_any_foreground();

    let mut cmd = std::process::Command::new("explorer.exe");
    if select_item {
        cmd.raw_arg(format_explorer_select_arg(&normalized)?);
    } else {
        cmd.arg(&normalized);
    }
    cmd.spawn()
        .map_err(|err| format!("Failed to launch explorer.exe: {err}"))?;

    let timeout = if has_existing_match {
        EXPLORER_EXISTING_TIMEOUT
    } else {
        EXPLORER_WINDOW_TIMEOUT
    };
    let deadline = Instant::now() + timeout;
    let mut target_hwnd = None;

    while Instant::now() < deadline {
        let current = explorer_win::list_visible_explorer_windows();
        target_hwnd = explorer_win::find_target_window(&before, &current, &folder_name, false);
        if target_hwnd.is_some() {
            break;
        }
        std::thread::sleep(EXPLORER_POLL_INTERVAL);
    }

    if target_hwnd.is_none() {
        let current = explorer_win::list_visible_explorer_windows();
        target_hwnd = explorer_win::find_target_window(&before, &current, &folder_name, true);
    }

    match target_hwnd {
        Some(hwnd) => {
            explorer_win::force_window_to_foreground(hwnd);
            tracing::info!(
                path = %normalized.display(),
                select_item,
                hwnd,
                "Revealed path in Explorer and raised window"
            );
        }
        None => {
            tracing::warn!(
                path = %normalized.display(),
                select_item,
                "Launched explorer.exe, but no matching CabinetWClass window appeared before timeout"
            );
        }
    }

    Ok(())
}

#[cfg(not(windows))]
fn open_folder_in_explorer(_dir: &Path) -> Result<(), String> {
    Err("Opening Explorer is only supported on Windows".to_string())
}

#[cfg(not(windows))]
pub(crate) fn reveal_path_in_explorer(_target: &Path, _select_item: bool) -> Result<(), String> {
    Err("Opening Explorer is only supported on Windows".to_string())
}

#[cfg(windows)]
mod explorer_win {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{BOOL, HWND};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    const ASFW_ANY: u32 = u32::MAX;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;
    const HWND_TOPMOST: HWND = -1;
    const HWND_NOTOPMOST: HWND = -2;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const EXPLORER_CLASS_NAME: &str = "CabinetWClass";

    #[link(name = "user32")]
    extern "system" {
        fn AllowSetForegroundWindow(dw_process_id: u32) -> BOOL;
        fn AttachThreadInput(id_attach: u32, id_attach_to: u32, attach: BOOL) -> BOOL;
        fn BringWindowToTop(hwnd: HWND) -> BOOL;
        fn EnumWindows(lp_enum_func: extern "system" fn(HWND, isize) -> BOOL, l_param: isize) -> BOOL;
        fn GetClassNameW(hwnd: HWND, lp_class_name: *mut u16, n_max_count: i32) -> i32;
        fn GetForegroundWindow() -> HWND;
        fn GetWindowTextW(hwnd: HWND, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn GetWindowThreadProcessId(hwnd: HWND, lpdw_process_id: *mut u32) -> u32;
        fn IsIconic(hwnd: HWND) -> BOOL;
        fn IsWindowVisible(hwnd: HWND) -> BOOL;
        fn SetActiveWindow(hwnd: HWND) -> HWND;
        fn SetForegroundWindow(hwnd: HWND) -> BOOL;
        fn SetWindowPos(
            hwnd: HWND,
            hwnd_insert_after: HWND,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> BOOL;
        fn ShowWindow(hwnd: HWND, cmd_show: i32) -> BOOL;
    }

    pub fn allow_any_foreground() {
        unsafe {
            AllowSetForegroundWindow(ASFW_ANY);
        }
    }

    pub fn list_visible_explorer_windows() -> Vec<(HWND, String)> {
        let mut windows: Vec<(HWND, String)> = Vec::new();
        let ptr = (&mut windows as *mut Vec<(HWND, String)>) as isize;
        unsafe {
            EnumWindows(collect_explorer_window, ptr);
        }
        windows
    }

    pub fn find_target_window(
        before: &[(HWND, String)],
        current: &[(HWND, String)],
        folder_name_lower: &str,
        allow_existing_match: bool,
    ) -> Option<HWND> {
        if let Some((hwnd, _)) = current
            .iter()
            .find(|(hwnd, title)| !title.is_empty() && !before.iter().any(|(b, _)| b == hwnd))
        {
            return Some(*hwnd);
        }

        if folder_name_lower.is_empty() {
            return None;
        }

        if let Some((hwnd, _)) = current.iter().find(|(hwnd, title)| {
            let matches_now = title.to_lowercase().contains(folder_name_lower);
            if !matches_now {
                return false;
            }
            let matched_before = before
                .iter()
                .find(|(b, _)| b == hwnd)
                .map(|(_, old_title)| old_title.to_lowercase().contains(folder_name_lower))
                .unwrap_or(false);
            !matched_before
        }) {
            return Some(*hwnd);
        }

        if allow_existing_match {
            return current
                .iter()
                .find(|(_, title)| title.to_lowercase().contains(folder_name_lower))
                .map(|(hwnd, _)| *hwnd);
        }

        None
    }

    pub fn force_window_to_foreground(hwnd: HWND) {
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }

            let cur_tid = GetCurrentThreadId();
            let fg_hwnd = GetForegroundWindow();
            let fg_tid = if fg_hwnd != 0 {
                GetWindowThreadProcessId(fg_hwnd, null_mut())
            } else {
                0
            };
            let target_tid = GetWindowThreadProcessId(hwnd, null_mut());

            let attached_fg =
                fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
            let attached_target = target_tid != 0
                && target_tid != cur_tid
                && target_tid != fg_tid
                && AttachThreadInput(cur_tid, target_tid, 1) != 0;

            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
            SetActiveWindow(hwnd);

            if attached_target {
                AttachThreadInput(cur_tid, target_tid, 0);
            }
            if attached_fg {
                AttachThreadInput(cur_tid, fg_tid, 0);
            }
        }
    }

    extern "system" fn collect_explorer_window(hwnd: HWND, l_param: isize) -> BOOL {
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }

            let mut class_buf = [0u16; 256];
            let class_len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
            if class_len <= 0 {
                return 1;
            }

            let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
            if class_name != EXPLORER_CLASS_NAME {
                return 1;
            }

            let mut title_buf = [0u16; 512];
            let title_len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
            let title = if title_len > 0 {
                String::from_utf16_lossy(&title_buf[..title_len as usize])
            } else {
                String::new()
            };

            let list = &mut *(l_param as *mut Vec<(HWND, String)>);
            list.push((hwnd, title));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_rules_dir_creates_directory_without_verbatim_prefix() {
        let base = std::env::temp_dir().join(format!("h2k_rules_dir_{}", uuid::Uuid::new_v4()));
        let resolved = resolve_rules_dir(&base).expect("rules dir should resolve");
        assert!(resolved.is_dir());
        assert!(resolved.is_absolute());
        assert!(!resolved.to_string_lossy().starts_with(r"\\?\"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn find_target_window_handles_new_tab_change_and_existing_fallback() {
        let before = vec![(101, "Downloads - File Explorer".to_string())];
        let after_new = vec![
            (101, "Downloads - File Explorer".to_string()),
            (202, "rules - File Explorer".to_string()),
        ];
        assert_eq!(
            explorer_win::find_target_window(&before, &after_new, "rules", false),
            Some(202)
        );

        let after_tab_switch = vec![(101, "rules - File Explorer".to_string())];
        assert_eq!(
            explorer_win::find_target_window(&before, &after_tab_switch, "rules", false),
            Some(101)
        );

        let already_open = vec![(303, "rules — Проводник".to_string())];
        assert_eq!(
            explorer_win::find_target_window(&already_open, &already_open, "rules", false),
            None
        );
        assert_eq!(
            explorer_win::find_target_window(&already_open, &already_open, "rules", true),
            Some(303)
        );
    }

    #[cfg(windows)]
    #[test]
    fn format_explorer_select_arg_uses_backslashes_and_rejects_quotes() {
        let arg = format_explorer_select_arg(Path::new("C:/Users/Test User/GemWebToAPI-TUI.bat"))
            .expect("select arg should format");
        assert_eq!(arg, r#"/select,"C:\Users\Test User\GemWebToAPI-TUI.bat""#);
        assert!(format_explorer_select_arg(Path::new(r#"C:\bad"name.txt"#)).is_err());
    }
}
