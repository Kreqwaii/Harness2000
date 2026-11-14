use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue},
    response::IntoResponse,
};

use crate::{error::AppError, state::AppState};

/// Serves a persisted image attachment by ID with its stored MIME type and immutable cache headers.
pub async fn get_attachment(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let (mime_type, filename, bytes) = state.attachments.load_attachment_bytes_by_id(&id).await?;

    let mut headers = HeaderMap::new();
    if let Ok(content_type) = HeaderValue::from_str(&mime_type) {
        headers.insert(header::CONTENT_TYPE, content_type);
    }
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    if let Ok(disp) = HeaderValue::from_str(&format!("inline; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, disp);
    }

    Ok((headers, bytes))
}
