use std::path::Path;

use chrono::Utc;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::error::AppError;
use crate::models::ProjectDto;

#[derive(sqlx::FromRow)]
struct ProjectRow {
    id: String,
    name: String,
    path: String,
    created_at: String,
}

impl From<ProjectRow> for ProjectDto {
    fn from(row: ProjectRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            path: row.path,
            created_at: row.created_at,
        }
    }
}

/// Validates that a raw path points to an existing directory, canonicalizes it,
/// and strips Windows verbatim path prefixes (`\\?\UNC\` -> `\\`, `\\?\` -> `""`).
pub fn normalize_fs_path(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest(
            "Project path cannot be empty".to_string(),
        ));
    }

    let metadata = std::fs::metadata(trimmed).map_err(|e| {
        AppError::BadRequest(format!("Invalid project path '{trimmed}': {e}"))
    })?;

    if !metadata.is_dir() {
        return Err(AppError::BadRequest(format!(
            "Project path '{trimmed}' is not a directory"
        )));
    }

    let canonical = std::fs::canonicalize(trimmed).map_err(|e| {
        AppError::BadRequest(format!(
            "Failed to canonicalize project path '{trimmed}': {e}"
        ))
    })?;

    let raw_str = canonical.to_string_lossy();
    let normalized = if let Some(unc_rest) = raw_str.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc_rest}")
    } else if let Some(rest) = raw_str.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw_str.into_owned()
    };

    Ok(normalized)
}

/// Lists all projects ordered by creation timestamp ascending, then name ascending.
pub async fn list_projects(pool: &SqlitePool) -> Result<Vec<ProjectDto>, AppError> {
    let rows = sqlx::query_as::<_, ProjectRow>(
        "SELECT id, name, path, created_at FROM projects ORDER BY created_at ASC, name ASC",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(ProjectDto::from).collect())
}

/// Fetches a single project by ID.
pub async fn get_project(pool: &SqlitePool, id: &str) -> Result<ProjectDto, AppError> {
    let row = sqlx::query_as::<_, ProjectRow>(
        "SELECT id, name, path, created_at FROM projects WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Project '{id}' not found")))?;

    Ok(ProjectDto::from(row))
}

/// Normalizes a project directory path and returns the existing project if already registered,
/// or inserts a new project with a derived name.
pub async fn create_or_get_project(
    pool: &SqlitePool,
    raw_path: &str,
    custom_name: Option<&str>,
) -> Result<ProjectDto, AppError> {
    let norm = normalize_fs_path(raw_path)?;

    if let Some(existing) = sqlx::query_as::<_, ProjectRow>(
        "SELECT id, name, path, created_at FROM projects WHERE path = ?",
    )
    .bind(&norm)
    .fetch_optional(pool)
    .await?
    {
        return Ok(ProjectDto::from(existing));
    }

    let name = custom_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            Path::new(&norm)
                .file_name()
                .map(|os| os.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| norm.clone());

    let id = Uuid::new_v4().to_string();
    let created_at = Utc::now().to_rfc3339();

    let insert_result = sqlx::query(
        "INSERT INTO projects (id, name, path, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&norm)
    .bind(&created_at)
    .execute(pool)
    .await;

    if let Err(err) = insert_result {
        if let Some(existing) = sqlx::query_as::<_, ProjectRow>(
            "SELECT id, name, path, created_at FROM projects WHERE path = ?",
        )
        .bind(&norm)
        .fetch_optional(pool)
        .await?
        {
            return Ok(ProjectDto::from(existing));
        }
        return Err(err.into());
    }

    Ok(ProjectDto {
        id,
        name,
        path: norm,
        created_at,
    })
}

/// Validates and updates a project's display name.
pub async fn update_project(
    pool: &SqlitePool,
    id: &str,
    name: &str,
) -> Result<ProjectDto, AppError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest(
            "Project name cannot be empty".to_string(),
        ));
    }

    let mut project = get_project(pool, id).await?;

    sqlx::query("UPDATE projects SET name = ? WHERE id = ?")
        .bind(trimmed)
        .bind(id)
        .execute(pool)
        .await?;

    project.name = trimmed.to_string();
    Ok(project)
}

/// Deletes a project by ID, returning `NotFound` if no matching row existed.
pub async fn delete_project(pool: &SqlitePool, id: &str) -> Result<(), AppError> {
    let result = sqlx::query("DELETE FROM projects WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Project '{id}' not found")));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn setup_test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS projects (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                path TEXT NOT NULL UNIQUE,
                created_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .expect("create projects table");

        pool
    }

    #[test]
    fn normalize_fs_path_rejects_empty_missing_and_files() {
        assert!(matches!(normalize_fs_path("   "), Err(AppError::BadRequest(_))));

        let base = std::env::temp_dir().join(format!("harness2000_proj_norm_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&base).expect("create temp dir");

        let missing = base.join("does_not_exist");
        assert!(matches!(
            normalize_fs_path(&missing.to_string_lossy()),
            Err(AppError::BadRequest(_))
        ));

        let file_path = base.join("sample.txt");
        std::fs::write(&file_path, b"hello").expect("write temp file");
        assert!(matches!(
            normalize_fs_path(&file_path.to_string_lossy()),
            Err(AppError::BadRequest(_))
        ));

        let padded = format!("  {}  ", base.to_string_lossy());
        let normalized = normalize_fs_path(&padded).expect("normalize valid directory");
        assert!(!normalized.starts_with(r"\\?\"));
        assert!(Path::new(&normalized).is_dir());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn create_or_get_project_deduplicates_and_crud_works() {
        let pool = setup_test_pool().await;
        let root = std::env::temp_dir().join(format!("harness2000_proj_crud_{}", Uuid::new_v4()));
        let dir_a = root.join("alpha-repo");
        let dir_b = root.join("beta-repo");
        std::fs::create_dir_all(&dir_a).expect("create dir_a");
        std::fs::create_dir_all(&dir_b).expect("create dir_b");

        let created_a = create_or_get_project(&pool, &dir_a.to_string_lossy(), None)
            .await
            .expect("create project a");
        assert_eq!(created_a.name, "alpha-repo");

        let padded_a = format!("  {}  ", dir_a.join(".").to_string_lossy());
        let fetched_a = create_or_get_project(&pool, &padded_a, Some("Ignored Name"))
            .await
            .expect("return existing project for same canonical path");
        assert_eq!(fetched_a.id, created_a.id);
        assert_eq!(fetched_a.path, created_a.path);
        assert_eq!(fetched_a.name, "alpha-repo");

        let created_b = create_or_get_project(&pool, &dir_b.to_string_lossy(), Some("  Custom Beta  "))
            .await
            .expect("create project b");
        assert_eq!(created_b.name, "Custom Beta");

        let listed = list_projects(&pool).await.expect("list projects");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, created_a.id);
        assert_eq!(listed[1].id, created_b.id);

        assert!(matches!(
            update_project(&pool, &created_a.id, "   ").await,
            Err(AppError::BadRequest(_))
        ));

        let updated = update_project(&pool, &created_a.id, "  Renamed Alpha  ")
            .await
            .expect("update project name");
        assert_eq!(updated.name, "Renamed Alpha");

        let got = get_project(&pool, &created_a.id)
            .await
            .expect("get updated project");
        assert_eq!(got.name, "Renamed Alpha");

        delete_project(&pool, &created_a.id)
            .await
            .expect("delete project a");
        assert!(matches!(
            delete_project(&pool, &created_a.id).await,
            Err(AppError::NotFound(_))
        ));
        assert!(matches!(
            get_project(&pool, &created_a.id).await,
            Err(AppError::NotFound(_))
        ));

        let _ = std::fs::remove_dir_all(&root);
    }
}
