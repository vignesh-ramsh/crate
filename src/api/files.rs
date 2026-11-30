//! `POST /v1/files` (multipart or resumable), `GET /v1/files/info/{id}`, `GET /v1/files/list`,
//! `DELETE /v1/files/{id}`, `POST /v1/files/thumbnails/{id}`.
//!
//! `{id}` is always either the file id (a UUIDv4) or the caller's own id given at upload.

use axum::{
    extract::{multipart::Field, FromRequest, Multipart, Path, Query, Request, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::{
    common::{self, check_free_space, find_active, ids_for_new_file, reserve_error, FileView},
    downloads, tus,
};
use crate::{
    app::AppState,
    error::{AppError, AppResult},
    media,
    paths::{self, Visibility},
    storage::{Layout, TempGuard},
    store::{Cursor, ThumbStatus, UploadSession},
    util,
};

struct Staged {
    guard: TempGuard,
    tmp: std::path::PathBuf,
    name: String,
    client_ct: Option<String>,
    head: Vec<u8>,
    size: u64,
    sha256: String,
}

/// `POST /v1/files`. Two ways in:
/// * `multipart/form-data` with `path`, `private` (0/1, default 1), `id` (optional) and `file`;
/// * the resumable (tus) protocol, selected by a `Tus-Resumable` header: creates an upload that is
///   then filled with `PATCH /v1/files/upload/{id}`.
pub async fn create(State(st): State<AppState>, req: Request) -> Response {
    if req.headers().contains_key("tus-resumable") {
        let headers = req.headers().clone();
        return tus::wrap(tus::create(st, headers).await);
    }
    create_multipart(st, req)
        .await
        .unwrap_or_else(|e| e.into_response())
}

async fn create_multipart(st: AppState, req: Request) -> AppResult<Response> {
    // The request size is a close upper bound of the file size.
    let incoming = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .unwrap_or(0);
    if incoming > st.cfg.upload.max_file_size.saturating_add(64 * 1024) {
        return Err(AppError::PayloadTooLarge(format!(
            "file exceeds {} bytes",
            st.cfg.upload.max_file_size
        )));
    }
    check_free_space(&st, incoming)?;
    let mut mp = Multipart::from_request(req, &())
        .await
        .map_err(|e| AppError::BadRequest(format!("invalid multipart request: {e}")))?;

    let (mut path, mut private, mut id): (Option<String>, Option<String>, Option<String>) =
        (None, None, None);
    let mut staged: Option<Staged> = None;
    while let Some(field) = mp.next_field().await.map_err(bad_multipart)? {
        match field.name() {
            Some("path") if path.is_none() => path = Some(small_text(field).await?),
            Some("private") if private.is_none() => private = Some(small_text(field).await?),
            Some("id") if id.is_none() => id = Some(small_text(field).await?),
            Some("file") if staged.is_none() => staged = Some(stage_file(&st, field).await?),
            Some(n @ ("path" | "private" | "id" | "file")) => {
                return Err(AppError::BadRequest(format!("duplicate '{n}' part")));
            }
            other => {
                return Err(AppError::BadRequest(format!(
                    "unexpected part {:?}",
                    other.unwrap_or("")
                )))
            }
        }
    }

    let mut staged = staged.ok_or_else(|| AppError::BadRequest("missing 'file' part".into()))?;
    let path = paths::normalize_path(path.as_deref().unwrap_or(""))?;
    let visibility = Visibility::from_optional_flag(private.as_deref())?;
    let (file_id, foreign_id) = ids_for_new_file(id.as_deref())?;

    let now = util::now_secs();
    let session = UploadSession {
        id: file_id,
        foreign_id,
        visibility,
        path,
        name: staged.name.clone(),
        content_type: staged.client_ct.clone().unwrap_or_default(),
        length: staged.size,
        offset: staged.size,
        expected_sha256: None,
        created_at: now,
        expires_at: now + st.cfg.upload.session_ttl_secs,
    };
    // Claim the ids first: a duplicate is refused here, atomically, before anything is moved into place.
    let s = session.clone();
    if let Some(e) = reserve_error(st.store.run(move |db| db.reserve(&s, usize::MAX)).await?) {
        return Err(e);
    }
    staged.guard.disarm();
    let meta = common::finalize(
        &st,
        session,
        staged.tmp.clone(),
        staged.sha256.clone(),
        staged.head.clone(),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(FileView::new(meta, &st))).into_response())
}

async fn stage_file(st: &AppState, mut field: Field<'_>) -> AppResult<Staged> {
    let name = util::sanitize_filename(field.file_name().unwrap_or("file"));
    let client_ct = field.content_type().map(str::to_owned);
    let tmp = st.layout.new_tmp_path();
    let guard = TempGuard::new(tmp.clone());
    let mut out = Layout::create_file(&tmp).await?;
    let mut hasher = Sha256::new();
    let mut head = Vec::with_capacity(media::SNIFF_LEN);
    let mut size: u64 = 0;
    let max = st.cfg.upload.max_file_size;
    while let Some(chunk) = field.chunk().await.map_err(bad_multipart)? {
        size += chunk.len() as u64;
        if size > max {
            return Err(AppError::PayloadTooLarge(format!(
                "file exceeds {max} bytes"
            )));
        }
        if head.len() < media::SNIFF_LEN {
            let take = (media::SNIFF_LEN - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
        }
        hasher.update(&chunk);
        out.write_all(&chunk).await?;
    }
    out.sync_all().await?;
    Ok(Staged {
        guard,
        tmp,
        name,
        client_ct,
        head,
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

/// `GET /v1/files/info/{id}`
pub async fn info(
    State(st): State<AppState>,
    Path(ident): Path<String>,
) -> AppResult<Json<FileView>> {
    let meta = find_active(&st, &ident).await?.ok_or(AppError::NotFound)?;
    Ok(Json(FileView::new(meta, &st)))
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// Folder to browse: `payroll`, `/payroll`, or empty / `/` for the top level.
    path: Option<String>,
    /// `0` or `1` to look at one tree only; absent = both, merged.
    private: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
    /// `true`: add `thumbnail_url` (a short-lived, reusable link) to images/videos that have a thumbnail.
    thumbs: Option<String>,
    /// Thumbnail size for `thumbs` (default: the configured default size).
    size: Option<String>,
    ttl_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct FolderView {
    name: String,
    path: String,
}

#[derive(Debug, Serialize)]
pub struct ListResponse {
    path: String,
    folders: Vec<FolderView>,
    files: Vec<FileView>,
    /// Pass back as `cursor` for the next page; `null` on the last page.
    next_cursor: Option<String>,
}

/// `GET /v1/files/list?path=`: the sub-folders and files directly inside a folder, folders first,
/// each part sorted by name. Deleted and unfinished files are not listed.
pub async fn list(
    State(st): State<AppState>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<ListResponse>> {
    let path = paths::normalize_folder(q.path.as_deref().unwrap_or(""))?;
    let vis = match q.private.as_deref() {
        None | Some("") => None,
        Some(v) => Some(Visibility::from_flag(v)?),
    };
    let cursor = match q.cursor.as_deref() {
        None | Some("") => None,
        Some(c) => {
            Some(Cursor::decode(c).ok_or_else(|| AppError::BadRequest("invalid cursor".into()))?)
        }
    };
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let want_thumbs = common::flag(&q.thumbs);
    let size = q
        .size
        .clone()
        .unwrap_or_else(|| st.thumbs.default_size().to_owned());
    if want_thumbs && !st.thumbs.is_size(&size) {
        return Err(AppError::BadRequest(format!(
            "unknown size, available: {}",
            st.thumbs.size_names().join(", ")
        )));
    }
    let ttl = q.ttl_secs.unwrap_or(st.cfg.link.default_ttl_secs);
    if ttl == 0 || ttl > st.cfg.link.max_ttl_secs {
        return Err(AppError::BadRequest(format!(
            "ttl_secs must be in 1..={}",
            st.cfg.link.max_ttl_secs
        )));
    }

    let p = path.clone();
    let page = st
        .store
        .run(move |s| s.list(&p, vis, cursor.as_ref(), limit))
        .await?;

    let mut files = Vec::with_capacity(page.files.len());
    for meta in page.files {
        let mut view = FileView::new(meta, &st);
        if want_thumbs
            && st.thumbs.enabled_for(view.meta.kind)
            && view.meta.thumbnail == ThumbStatus::Ready
        {
            // Only if this size already exists: a listing never starts renders.
            let rel = view.meta.thumb_rel_uri(&size);
            if tokio::fs::try_exists(st.layout.abs(&rel))
                .await
                .unwrap_or(false)
            {
                let variant = crate::links::Variant::Thumbnail { size: size.clone() };
                let (url, _) =
                    downloads::mint_link(&st, &view.meta, variant, ttl, false, None).await?;
                view.thumbnail_url = Some(url);
            }
        }
        files.push(view);
    }
    Ok(Json(ListResponse {
        path,
        folders: page
            .folders
            .into_iter()
            .map(|f| FolderView {
                name: f.name,
                path: f.path,
            })
            .collect(),
        files,
        next_cursor: page.next_cursor.map(|c| c.encode()),
    }))
}

/// `DELETE /v1/files/{id}`: **soft delete**. The file disappears at once (lookups, listings, links,
/// public URLs); the bytes and the metadata row stay until the purge job removes them after
/// `purge.retention_days`. The caller's own id is free for reuse immediately. If the id belongs to an
/// upload that is still running, the upload is aborted instead.
pub async fn delete(
    State(st): State<AppState>,
    Path(ident): Path<String>,
) -> AppResult<StatusCode> {
    let i = ident.clone();
    if let Some(session) = st.store.run(move |s| s.find_upload(&i)).await? {
        common::release(&st, &session.id, st.layout.upload_path(&session.id)).await;
        tracing::info!(file_id = %session.id, "upload aborted");
        return Ok(StatusCode::NO_CONTENT);
    }
    let meta = find_active(&st, &ident).await?.ok_or(AppError::NotFound)?;
    let (id, now) = (meta.id.clone(), util::now_secs());
    st.store
        .run(move |s| s.soft_delete(&id, now))
        .await?
        .ok_or(AppError::NotFound)?;
    tracing::info!(file_id = %meta.id, "file soft-deleted");
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/files/thumbnails/{id}`: drop all thumbnails of a file and render the default size again
/// (after changing thumbnail settings, or to retry a failed render).
pub async fn regenerate_thumbnails(
    State(st): State<AppState>,
    Path(ident): Path<String>,
) -> AppResult<Json<FileView>> {
    let meta = find_active(&st, &ident).await?.ok_or(AppError::NotFound)?;
    if !st.thumbs.enabled_for(meta.kind) {
        return Err(AppError::BadRequest("this file has no thumbnails".into()));
    }
    st.thumbs.remove_all(&st.layout, &meta).await;
    let fid = meta.id.clone();
    let meta = st
        .store
        .run(move |s| s.set_thumbnail(&fid, ThumbStatus::Pending))
        .await?
        .ok_or(AppError::NotFound)?;
    let size = st.thumbs.default_size().to_owned();
    let _ = st.thumbs.ensure(&st, &meta, &size).await;
    let meta = find_active(&st, &meta.id)
        .await?
        .ok_or(AppError::NotFound)?;
    Ok(Json(FileView::new(meta, &st)))
}
