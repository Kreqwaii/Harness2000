use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

use crate::{
    db,
    error::AppError,
    models::{CreateProjectRequest, GlobalEvent, ProjectDto, UpdateProjectRequest},
    state::AppState,
};

#[cfg(windows)]
const FOLDER_PICKER_SCRIPT: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.Application]::EnableVisualStyles()
$owner = New-Object System.Windows.Forms.Form
$owner.TopMost = $true
$owner.ShowInTaskbar = $false
$owner.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
$owner.StartPosition = [System.Windows.Forms.FormStartPosition]::CenterScreen
$owner.Opacity = 0
$owner.Width = 1
$owner.Height = 1
$owner.Show()
$owner.Activate()
$dialog = New-Object System.Windows.Forms.FolderBrowserDialog
$dialog.Description = 'Select Project Folder'
$dialog.ShowNewFolderButton = $true
$selected = $null
try {
    if ($dialog.ShowDialog($owner) -eq [System.Windows.Forms.DialogResult]::OK) {
        $selected = $dialog.SelectedPath
    }
} finally {
    $dialog.Dispose()
    $owner.Close()
    $owner.Dispose()
}
if ($selected) {
    [Console]::Out.Write($selected)
}
"#;

/// Lists all registered projects ordered by creation time and name.
pub async fn list_projects(State(state): State<AppState>) -> Result<Json<Vec<ProjectDto>>, AppError> {
    let projects = db::projects::list_projects(&state.db).await?;
    Ok(Json(projects))
}

/// Registers a project directory (or returns the existing record for that path).
pub async fn create_project(
    State(state): State<AppState>,
    Json(req): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<ProjectDto>), AppError> {
    let project =
        db::projects::create_or_get_project(&state.db, &req.path, req.name.as_deref()).await?;
    state.broadcast_event(GlobalEvent::ProjectsChanged);
    tracing::info!(project_id = %project.id, path = %project.path, "Created or retrieved project");
    Ok((StatusCode::CREATED, Json(project)))
}

/// Renames an existing project by ID.
pub async fn update_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProjectRequest>,
) -> Result<Json<ProjectDto>, AppError> {
    let project = db::projects::update_project(&state.db, &id, &req.name).await?;
    state.broadcast_event(GlobalEvent::ProjectsChanged);
    tracing::info!(project_id = %project.id, name = %project.name, "Updated project");
    Ok(Json(project))
}

/// Deletes a project by ID without touching files on disk.
pub async fn delete_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    db::projects::delete_project(&state.db, &id).await?;
    state.broadcast_event(GlobalEvent::ProjectsChanged);
    tracing::info!(project_id = %id, "Deleted project");
    Ok(Json(json!({ "ok": true })))
}

/// Opens a native Windows folder browser dialog and returns the selected path or null if cancelled.
pub async fn pick_project_folder() -> Result<Json<Value>, AppError> {
    let selected = tokio::task::spawn_blocking(run_native_folder_picker)
        .await
        .map_err(|err| AppError::Internal(format!("Folder picker task failed: {err}")))??;

    Ok(Json(json!({ "path": selected })))
}

#[cfg(windows)]
fn run_native_folder_picker() -> Result<Option<String>, AppError> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    use crate::tools::job_object::{encode_powershell_utf8_command, CREATE_NO_WINDOW};

    let encoded = encode_powershell_utf8_command(FOLDER_PICKER_SCRIPT);
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-STA",
        "-WindowStyle",
        "Hidden",
        "-EncodedCommand",
        &encoded,
    ]);
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .map_err(|err| AppError::Internal(format!("Failed to launch folder picker: {err}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(AppError::Internal(format!(
            "Folder picker failed ({}): {stderr}",
            output.status
        )));
    }

    let selected = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if selected.is_empty() {
        Ok(None)
    } else {
        Ok(Some(selected))
    }
}

#[cfg(not(windows))]
fn run_native_folder_picker() -> Result<Option<String>, AppError> {
    Err(AppError::BadRequest(
        "Native folder picker is only supported on Windows".to_string(),
    ))
}
