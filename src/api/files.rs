//! `POST /v1/files` (multipart), `GET /v1/files`, `GET|DELETE /v1/files/{id}`.

use axum::{
    extract::{multipart::Field, Multipart, Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::{
    app::AppState,
    error::{AppError, AppResult},
    paths::{self, Visibility},
    storage::{Layout, TempGuard},
    store::FileMeta,
    util,
};

#[derive(Debug, Serialize)]
pub struct FileView {
    #[serde(flatten)]
    pub meta: FileMeta,
    /// Permanent URL, only for public files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
}

impl FileView {
    pub fn new(meta: FileMeta, st: &AppState) -> Self {
        let public_url = (meta.visibility == Visibility::Public).then(|| {
            format!(
                "{}/p/{}/{}",
                st.cfg.public_base_url,
                meta.id,
                util::url_segment(&meta.name)
            )
        });
        Self { meta, public_url }
    }
}

struct Staged {
    guard: TempGuard,
    tmp: std::path::PathBuf,
    name: String,
    content_type: String,
    size: u64,
    sha256: String,
}

/// Multipart fields: `path` (required), `private` (0/1, default 1), `file`.
/// The file part is streamed to disk and hashed on the fly; memory use is
/// constant regardless of file size. Field order does not matter.
pub async fn upload(
    State(st): State<AppState>,
    mut mp: Multipart,
) -> AppResult<(StatusCode, Json<FileView>)> {
    let mut path: Option<String> = None;
    let mut private: Option<String> = None;
    let mut staged: Option<Staged> = None;

    while let Some(field) = mp.next_field().await.map_err(bad_multipart)? {
        match field.name() {
            Some("path") => path = Some(small_text(field).await?),
            Some("private") => private = Some(small_text(field).await?),
            Some("file") => {
                if staged.is_some() {
                    return Err(AppError::BadRequest(
                        "only one 'file' part per request".into(),
                    ));
                }
                staged = Some(stage_file(&st, field).await?);
            }
            _ => {
                // Unknown part: drain and ignore.
                let mut f = field;
                while f.chunk().await.map_err(bad_multipart)?.is_some() {}
            }
        }
    }

    let mut staged = staged.ok_or_else(|| AppError::BadRequest("missing 'file' part".into()))?;
    let path = paths::normalize_path(path.as_deref().unwrap_or(""))?;
    let visibility = Visibility::from_optional_flag(private.as_deref())?;

    let meta = FileMeta {
        id: paths::new_id(),
        visibility,
        path,
        name: staged.name.clone(),
        content_type: staged.content_type.clone(),
        size: staged.size,
        sha256: staged.sha256.clone(),
        created_at: util::now_secs(),
    };
    let dest = st.layout.commit(staged.tmp.clone(), meta.rel_uri()).await?;
    staged.guard.disarm();

    let m = meta.clone();
    if let Err(e) = st.store.run(move |s| s.put_file(&m)).await {
        Layout::remove_quiet(dest).await;
        return Err(e.into());
    }
    tracing::info!(id = %meta.id, size = meta.size, vis = meta.visibility.as_str(), "file stored");
    Ok((StatusCode::CREATED, Json(FileView::new(meta, &st))))
}

async fn stage_file(st: &AppState, mut field: Field<'_>) -> AppResult<Staged> {
    let name = util::sanitize_filename(field.file_name().unwrap_or("file"));
    let content_type = util::content_type_for(field.content_type(), &name);
    let tmp = st.layout.new_tmp_path();
    let guard = TempGuard::new(tmp.clone());
    let mut out = Layout::create_file(&tmp).await?;
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let max = st.cfg.upload.max_file_size;
    while let Some(chunk) = field.chunk().await.map_err(bad_multipart)? {
        size += chunk.len() as u64;
        if size > max {
            return Err(AppError::PayloadTooLarge(format!(
                "file exceeds {max} bytes"
            )));
        }
        hasher.update(&chunk);
        out.write_all(&chunk).await?;
    }
    out.sync_all().await?;
    Ok(Staged {
        guard,
        tmp,
        name,
        content_type,
        size,
        sha256: hex::encode(hasher.finalize()),
    })
}

async fn small_text(mut field: Field<'_>) -> AppResult<String> {
    let mut buf = Vec::new();
    while let Some(c) = field.chunk().await.map_err(bad_multipart)? {
        buf.extend_from_slice(&c);
        if buf.len() > 1024 {
            return Err(AppError::BadRequest("text field too long".into()));
        }
    }
    String::from_utf8(buf).map_err(|_| AppError::BadRequest("text field is not UTF-8".into()))
}

fn bad_multipart(e: axum::extract::multipart::MultipartError) -> AppError {
    AppError::BadRequest(format!("invalid multipart body: {e}"))
}

pub async fn get(State(st): State<AppState>, Path(id): Path<String>) -> AppResult<Json<FileView>> {
    if !paths::is_file_id(&id) {
        return Err(AppError::NotFound);
    }
    let meta = st
        .store
        .run(move |s| s.get_file(&id))
        .await?
        .ok_or(AppError::NotFound)?;
    Ok(Json(FileView::new(meta, &st)))
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    path: String,
    private: Option<String>,
    #[serde(default)]
    recursive: bool,
    limit: Option<usize>,
}

pub async fn list(
    State(st): State<AppState>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Vec<FileView>>> {
    let path = paths::normalize_path(&q.path)?;
    let vis = Visibility::from_optional_flag(q.private.as_deref())?;
    let limit = q.limit.unwrap_or(1000).clamp(1, 10_000);
    let rows = st
        .store
        .run(move |s| s.list_files(vis, &path, q.recursive, limit))
        .await?;
    Ok(Json(
        rows.into_iter().map(|m| FileView::new(m, &st)).collect(),
    ))
}

/// Removes metadata first (so no new link can resolve), then the bytes.
/// Outstanding links for the file stop working immediately.
pub async fn delete(State(st): State<AppState>, Path(id): Path<String>) -> AppResult<StatusCode> {
    if !paths::is_file_id(&id) {
        return Err(AppError::NotFound);
    }
    let meta = st
        .store
        .run(move |s| s.delete_file(&id))
        .await?
        .ok_or(AppError::NotFound)?;
    Layout::remove_quiet(st.layout.abs(&meta.rel_uri())).await;
    tracing::info!(id = %meta.id, "file deleted");
    Ok(StatusCode::NO_CONTENT)
}
